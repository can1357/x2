//! [`Rt`]: the runtime context every operation receives.
//!
//! **How it is passed.** Explicitly, as `rt: &mut Rt`, to every function that can allocate,
//! raise or run Python code; there is no hidden global. `Rt` is `#[repr(C)]` with the
//! [`abi::Thread`] as its first field, and `vm` keeps `Rt` as the first field of its own
//! thread state, so the `*mut Thread` an `extern "C"` slow path receives *is* the runtime:
//! [`Rt::from_thread`] is a pointer cast.
//!
//! **What it holds.** The heap; the builtin type objects; the interned identifiers
//! ([`Rt::name`]); canonical singletons and small caches ([`Singletons`]); the interned-string
//! table; the weak-reference table ([`crate::weakref`]); the call hook `vm` installs
//! ([`Hooks`]), the import hook ([`Rt::set_import_hook`]), the unraisable-exception hook
//! ([`Rt::set_unraisable_hook`]), the warning hook ([`Rt::set_warning_hook`]) and the codec
//! hooks `builtins` installs ([`crate::codec_registry`]); the pending exception (in `th.exc`,
//! see [`crate::error`]); and the guards against unbounded native recursion.
//!
//! **Roots.** Everything `Rt` holds is reported to the collector by [`Rt::report_roots`] and
//! the weak tables (interned strings, weak references) are swept by [`Rt::sweep_weak`]. The
//! embedder's [`gc::RootSource`] calls both, and reports the value stack itself (only `vm`
//! knows the running frame's size, PLAN.md §2.5 F1).

use core::hint::black_box;
use core::mem::offset_of;
use core::slice;
use std::hash::{BuildHasher, RandomState};

use abi::{Thread, Value};
use gc::{Heap, HeapConfig, HeapError, Liveness, Roots, SizeFn};

use crate::codec_registry::CodecState;
use crate::error::{ErrArg, Exc, PyResult};
use crate::intern::{self, Interned};
use crate::layout::Gc;
use crate::names::Name;
use crate::registry::{BuiltinType, BuiltinTypes};
use crate::typeobj::{MethodDef, Type};
use crate::warnings::WarningHook;
use crate::weakref::WeakTable;

/// Calls any callable: `callable(*args[..n], **dict(zip(kwnames, args[n..])))` where
/// `kwnames` is a `tuple` of `k` names (or `Value::NONE`) and `n = args.len() - k`.
pub type CallHook = fn(&mut Rt, Value, &[Value], Value) -> PyResult<Value>;

/// Imports a module by its absolute dotted name (a `str`) and returns the module object, as
/// `import name` would (`vm` installs it; see [`Rt::import_module`]).
pub type ImportHook = fn(&mut Rt, Value) -> PyResult<Value>;

/// Advances a generator as CPython's `gen_iternext` does.
///
/// `Ok(Some(item))` on a yield,
/// `Ok(None)` when it returns `None` (no exception is created), and `Err` with
/// `StopIteration(value)` pending when it returns another value, or with whatever it
/// raised.
///
/// Installed by the vm; [`crate::container::next`] uses it for generators.
pub type GeneratorNextHook = fn(&mut Rt, Value) -> PyResult<Option<Value>>;

/// Reports an exception that cannot be raised (`sys.unraisablehook`): `(exception instance,
/// object or None, message)`; an empty message means no message. Installed by the vm; see
/// [`Rt::report_unraisable`].
pub type UnraisableHook = fn(&mut Rt, Value, Value, &str);

/// Entry points into the interpreter, which lives in a crate above this one.
#[derive(Clone, Copy, Debug)]
pub struct Hooks {
    /// Runs any callable, Python functions included (`vm::call`, PLAN.md §2.5 F5). It may
    /// run arbitrary Python code, allocate and collect, and it enforces the recursion limit.
    pub call: CallHook,
}

/// Runtime settings fixed at creation.
#[derive(Clone, Copy, Debug)]
pub struct RtConfig {
    /// Heap sizing and stress mode.
    pub heap: HeapConfig,
    /// Native stack the runtime may use below the point where it was created before deep
    /// Rust recursion (`repr` of nested containers, comparisons, hashing) raises
    /// `RecursionError`. Keep it well under the thread's stack size.
    pub native_stack_bytes: usize,
    /// Seed for the `str`/`bytes` hash key (`PYTHONHASHSEED`); `None` picks a random key.
    pub hash_seed: Option<u64>,
}

impl Default for RtConfig {
    fn default() -> Self {
        Self {
            heap: HeapConfig::default(),
            native_stack_bytes: 6 << 20,
            hash_seed: None,
        }
    }
}

/// Canonical objects and small caches, created by the module that owns each and shared by
/// everyone. Each is `Value::UNBOUND` until its module's `init` sets it.
#[derive(Debug)]
pub struct Singletons {
    /// `''` (set by `string::init`).
    pub empty_str: Value,
    /// `b''` (set by `bytes::init`).
    pub empty_bytes: Value,
    /// `()` (set by `tuple::init`).
    pub empty_tuple: Value,
    /// One-character strings for U+0000..=U+00FF (set by `string::init`).
    pub latin1_chars: [Value; 256],
    /// One-byte `bytes` objects (set by `bytes::init`).
    pub single_bytes: [Value; 256],
    /// A preallocated `MemoryError` instance, so materialising one never allocates (set by
    /// `exceptions::init`).
    pub memory_error: Value,
}

impl Singletons {
    /// Nothing created yet.
    const EMPTY: Self = Self {
        empty_str: Value::UNBOUND,
        empty_bytes: Value::UNBOUND,
        empty_tuple: Value::UNBOUND,
        latin1_chars: [Value::UNBOUND; 256],
        single_bytes: [Value::UNBOUND; 256],
        memory_error: Value::UNBOUND,
    };

    /// Reports every singleton as a root.
    fn report(&self, roots: &mut Roots<'_>) {
        roots.values(&[
            self.empty_str,
            self.empty_bytes,
            self.empty_tuple,
            self.memory_error,
        ]);
        roots.values(&self.latin1_chars);
        roots.values(&self.single_bytes);
    }
}

/// No methods: the table entry of builtin types whose module records none.
const NO_METHODS: &[MethodDef] = &[];

/// The runtime context. See the module docs.
#[repr(C)]
pub struct Rt {
    /// The thread state handlers and slow paths see; the first field, so a `*mut Thread`
    /// handed out by `vm` points at the runtime.
    pub th: Thread,
    /// The garbage-collected heap.
    pub(crate) heap: Heap,
    /// Interpreter entry points.
    hooks: Hooks,
    /// Builtin type objects.
    pub(crate) types: BuiltinTypes,
    /// Interpreter-provided traceback type, rooted here after registration.
    pub(crate) traceback_type: Option<Gc<Type>>,
    /// Interned identifiers, indexed by [`Name`].
    pub(crate) names: [Value; Name::COUNT],
    /// Canonical singletons and caches.
    pub consts: Singletons,
    /// The weak interned-string table (owned by `crate::intern`).
    pub interned: Interned,
    /// The weak-reference table and callback queue ([`crate::weakref`]).
    pub(crate) weak: WeakTable,
    /// Codec hooks and overridden error-handler names ([`crate::codec_registry`]).
    pub(crate) codecs: CodecState,
    /// Reusable code-point buffers of the text formatters ([`crate::format`]); code points
    /// only, never values.
    pub(crate) text_scratch: Vec<Vec<u32>>,
    /// The import hook, once `vm` installed it.
    import_hook: Option<ImportHook>,
    /// The generator-advance hook, once `vm` installed it.
    pub(crate) generator_next_hook: Option<GeneratorNextHook>,
    /// The unraisable-exception hook, once `builtins` installed it.
    unraisable_hook: Option<UnraisableHook>,
    /// The warning hook ([`crate::warnings`]), once `builtins` installed it.
    pub(crate) warning_hook: Option<WarningHook>,
    /// The `-b` level, `sys.flags.bytes_warning` ([`Rt::set_bytes_warning`]).
    pub(crate) bytes_warning: u8,
    /// The `SipHash-1-3` key for `str` and `bytes` hashes; fixed for the runtime's lifetime.
    pub hash_key: [u64; 2],
    /// `sys.get_int_max_str_digits()`: the int↔decimal-string conversion limit.
    pub int_max_str_digits: usize,
    /// Constructor argument of a lazily raised pending exception ([`crate::error`]).
    pub(crate) pending_arg: ErrArg,
    /// Method tables recorded by the type modules for typeops to install.
    pub(crate) builtin_methods: [&'static [MethodDef]; BuiltinType::COUNT],
    /// Content-size function per storage family, to locate trailing fields of any object.
    pub(crate) content_sizes: [Option<SizeFn>; 256],
    /// Next type version tag; 0 once exhausted.
    pub(crate) next_type_version: u32,
    /// Native stack address when the runtime was created.
    native_stack_anchor: usize,
    /// Lowest native stack address deep Rust recursion may reach.
    native_stack_limit: usize,
    /// Objects whose `repr` is in progress, innermost last ([`Rt::repr_guard`]).
    repr_active: Vec<Value>,
}

const _: () = assert!(
    offset_of!(Rt, th) == 0,
    "Thread must be the first field of Rt"
);

impl Rt {
    /// CPython's default `sys.get_int_max_str_digits()`.
    pub const DEFAULT_INT_MAX_STR_DIGITS: usize = 4300;

    /// A runtime around the thread state `th`, with an empty heap and no types yet.
    ///
    /// Next, the embedder moves the runtime to its final address, points the heap's root
    /// source at it, and calls [`Rt::bootstrap`].
    pub fn new(th: Thread, config: RtConfig, hooks: Hooks) -> Result<Self, HeapError> {
        let anchor = native_stack_position();
        Ok(Self {
            th,
            heap: Heap::new(config.heap)?,
            hooks,
            types: BuiltinTypes::EMPTY,
            traceback_type: None,
            names: [Value::UNBOUND; Name::COUNT],
            consts: Singletons::EMPTY,
            interned: Interned::new(),
            weak: WeakTable::new(),
            codecs: CodecState::default(),
            text_scratch: Vec::new(),
            import_hook: None,
            generator_next_hook: None,
            unraisable_hook: None,
            warning_hook: None,
            bytes_warning: 0,
            hash_key: hash_key(config.hash_seed),
            int_max_str_digits: Self::DEFAULT_INT_MAX_STR_DIGITS,
            pending_arg: ErrArg::Empty,
            builtin_methods: [NO_METHODS; BuiltinType::COUNT],
            content_sizes: [None; 256],
            next_type_version: 1,
            native_stack_anchor: anchor,
            native_stack_limit: anchor.saturating_sub(config.native_stack_bytes),
            repr_active: Vec::new(),
        })
    }

    /// Registers and roots the interpreter's traceback type once, after its type is ready.
    pub fn set_traceback_type(&mut self, ty: Gc<Type>) {
        assert!(
            self.traceback_type.is_none(),
            "traceback type already registered"
        );
        self.traceback_type = Some(ty);
    }

    /// The runtime a `*mut Thread` from `vm` belongs to.
    ///
    /// # Safety
    /// `th` points at the `th` field of a live `Rt` (true of every thread pointer `vm` hands
    /// out), and no other reference to that runtime is used while the result is.
    #[inline(always)]
    pub const unsafe fn from_thread<'a>(th: *mut Thread) -> &'a mut Self {
        // SAFETY: `th` is the first field of a `#[repr(C)]` `Rt` (caller contract).
        unsafe { &mut *th.cast::<Self>() }
    }

    /// The heap.
    #[inline]
    pub const fn heap(&self) -> &Heap {
        &self.heap
    }

    /// The heap, mutably: root-source installation, stress toggles, verification.
    #[inline]
    pub const fn heap_mut(&mut self) -> &mut Heap {
        &mut self.heap
    }

    /// Runs a full collection now.
    pub fn collect(&mut self) {
        self.heap.collect();
    }

    /// Calls `callable(*args)` through the interpreter's call hook.
    #[inline]
    pub fn call(&mut self, callable: Value, args: &[Value]) -> PyResult<Value> {
        (self.hooks.call)(self, callable, args, Value::NONE)
    }

    /// Calls `callable` with keyword arguments; see [`CallHook`] for the argument layout.
    #[inline]
    pub fn call_kw(&mut self, callable: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
        (self.hooks.call)(self, callable, args, kwnames)
    }

    /// Raises `RecursionError` when deep Rust recursion is about to exhaust the native stack.
    /// `context` completes the message, as in `" while getting the repr of an object"`.
    ///
    /// Every Rust function that recurses on the structure of Python objects (`repr`, `==`,
    /// `hash` of nested containers, …) calls this once per level.
    #[inline]
    pub fn check_native_stack(&mut self, context: &'static str) -> PyResult<()> {
        let here = native_stack_position();
        if here >= self.native_stack_limit {
            return Ok(());
        }
        let used = self.native_stack_anchor.saturating_sub(here) / 1024;
        Err(self.raise(
            Exc::RecursionError,
            format_args!("Stack overflow (used {used} kB){context}"),
        ))
    }

    /// Runs `body` as the `repr` of `object` unless that repr is already in progress further
    /// up (a self-containing container), in which case it returns `Ok(None)` and the caller
    /// writes `[...]`, `{...}` or `...` instead (CPython's `Py_ReprEnter`).
    pub fn repr_guard(
        &mut self,
        object: Value,
        body: impl FnOnce(&mut Self) -> PyResult<Value>,
    ) -> PyResult<Option<Value>> {
        if self.repr_active.contains(&object) {
            return Ok(None);
        }
        self.check_native_stack(" while getting the repr of an object")?;
        self.repr_active.push(object);
        let result = body(self);
        let finished = self.repr_active.pop();
        debug_assert_eq!(finished, Some(object), "repr guard stack out of order");
        result.map(Some)
    }

    /// Reports every value the runtime holds to the collector; the embedder's
    /// [`gc::RootSource::report`] calls it.
    ///
    /// Covers the pending exception, the thread's registered extra roots, the builtin types,
    /// interned names, singletons, the traceback type, in-progress reprs and the queued
    /// weak-reference callbacks. Not the weak tables. The value stack is the embedder's.
    ///
    /// # Safety
    /// `rt` points at a live runtime. It may be called while a `&mut Rt` is suspended inside
    /// an allocation; it only reads fields that allocation does not touch.
    pub unsafe fn report_roots(rt: *const Self, roots: &mut Roots<'_>) {
        // SAFETY: the caller guarantees a live runtime; only these fields are borrowed.
        let (th, types, traceback_type, names, consts, pending, active, weak) = unsafe {
            (
                &(*rt).th,
                &(*rt).types,
                (*rt).traceback_type,
                &(*rt).names,
                &(*rt).consts,
                &(*rt).pending_arg,
                &(*rt).repr_active,
                &(*rt).weak,
            )
        };
        roots.value(th.exc);
        let mut node = th.extra_roots();
        while !node.is_null() {
            // SAFETY: linked root ranges stay valid until unlinked, and cover `len` values.
            let range = unsafe { &*node };
            // SAFETY: as above.
            roots.values(unsafe { slice::from_raw_parts(range.start(), range.len()) });
            node = range.next();
        }
        for ty in types.iter() {
            roots.object(ty.as_ptr());
        }
        if let Some(ty) = traceback_type {
            roots.object(ty.as_ptr());
        }
        roots.values(names);
        consts.report(roots);
        if let Some(value) = pending.value() {
            roots.value(value);
        }
        roots.values(active);
        weak.report(roots);
    }

    /// Clears entries for dead objects from the runtime's weak tables; the embedder's
    /// [`gc::RootSource::sweep_weak`] calls it, after marking and before anything is freed.
    ///
    /// Interned strings: dead entries are dropped. Weak references: see
    /// [`crate::weakref`]; dead references are dropped, live ones to dead referents are
    /// cleared and their callbacks queued, raising `Thread::POLL_WEAKREF`.
    ///
    /// # Safety
    /// As for [`Rt::report_roots`]; only the two tables and `th.poll` (atomic) are touched.
    pub unsafe fn sweep_weak(rt: *mut Self, liveness: &Liveness<'_>) {
        // SAFETY: the caller guarantees a live runtime; only these fields are borrowed.
        let (interned, weak, th) = unsafe { (&mut (*rt).interned, &mut (*rt).weak, &(*rt).th) };
        interned.sweep(liveness);
        weak.sweep(liveness, th);
    }

    /// Installs the generator-advance hook (`vm`, at startup).
    pub const fn set_generator_next_hook(&mut self, hook: GeneratorNextHook) {
        self.generator_next_hook = Some(hook);
    }

    /// Installs the import hook (`vm`, after bootstrap).
    pub const fn set_import_hook(&mut self, hook: ImportHook) {
        self.import_hook = Some(hook);
    }

    /// Imports the module `name` (absolute, dotted) through the import hook, for runtime code
    /// that needs a Python module (`object.__reduce_ex__` imports `copyreg`). Without a hook,
    /// raises `ModuleNotFoundError: No module named '<name>'`.
    pub fn import_module(&mut self, name: &'static str) -> PyResult<Value> {
        let Some(hook) = self.import_hook else {
            return Err(self.raise(
                Exc::ModuleNotFoundError,
                format_args!("No module named '{name}'"),
            ));
        };
        let name = intern::intern_static(self, name)?;
        hook(self, name)
    }

    /// Installs the unraisable-exception hook (the vm, which forwards to
    /// `sys.unraisablehook`).
    pub const fn set_unraisable_hook(&mut self, hook: UnraisableHook) {
        self.unraisable_hook = Some(hook);
    }

    /// Reports `exception` (an exception instance) that cannot be raised, CPython's
    /// `PyErr_FormatUnraisable`: `object` is what it happened in, or `Value::NONE`; `message`
    /// is the `err_msg` (empty for none). Call with no exception pending; none is
    /// pending on return. Without a hook, or if the hook itself raises, the exception is
    /// discarded.
    pub fn report_unraisable(&mut self, exception: Value, object: Value, message: &str) {
        debug_assert!(
            !self.is_pending(),
            "report_unraisable with an exception pending"
        );
        if let Some(hook) = self.unraisable_hook {
            hook(self, exception, object, message);
        }
        self.clear_exception();
    }

    /// Takes the pending exception (materialising a lazy one) and reports it as
    /// unraisable; see [`Rt::report_unraisable`]. Does nothing when no exception is pending.
    pub fn report_pending_unraisable(&mut self, object: Value, message: &str) {
        if !self.is_pending() {
            return;
        }
        let exception = self.take_exception();
        self.report_unraisable(exception, object, message);
    }
}

/// An address on the current native stack, for the recursion guard. The stack grows down on
/// every supported target.
#[inline(never)]
fn native_stack_position() -> usize {
    let marker = 0_u8;
    black_box(&raw const marker).addr()
}

/// The SipHash key: derived from `seed` (splitmix64) when given, random otherwise.
fn hash_key(seed: Option<u64>) -> [u64; 2] {
    if let Some(seed) = seed {
        let first = splitmix64(seed);
        [first, splitmix64(first)]
    } else {
        let random = RandomState::new();
        [random.hash_one(0_u64), random.hash_one(1_u64)]
    }
}

/// One step of splitmix64: a bijective scrambler from a seed to a well-mixed word.
const fn splitmix64(state: u64) -> u64 {
    let mut z = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}
