//! [`Rt`]: the runtime context every operation receives.
//!
//! **How it is passed.** Explicitly, as `rt: &mut Rt`, to every function that can allocate,
//! raise or run Python code; there is no hidden global. [`Rt::from_thread`] follows the
//! runtime context link in the [`abi::Thread`] handed to an `extern "C"` slow path.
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
//! knows the running frame's size, F1).

use core::hint::cold_path;
use core::mem::offset_of;
use core::ptr::NonNull;
use core::slice;
use std::hash::{BuildHasher, RandomState};

use abi::{GcHeader, Thread, Value};
use gc::{Heap, HeapConfig, HeapError, Liveness, Roots, SizeFn};

use crate::codec_registry::CodecState;
use crate::container::{Consumed, GeneratorSink};
use crate::error::{ErrArg, Exc, PyResult};
use crate::intern::{self, Interned};
use crate::layout::{Gc, header_type, object_of};
use crate::mro::MethodCache;
use crate::names::Name;
use crate::registry::{BuiltinType, BuiltinTypes};
use crate::subclasses::Subclasses;
use crate::typeobj::{MethodDef, Type, TypeFlags};
use crate::warnings::WarningHook;
use crate::weakref::WeakTable;

mod image;

pub use image::PendingRuntime;

/// True when `value` is a lazy-import object: its type carries [`TypeFlags::LAZY_IMPORT`]
/// (needs no runtime, for interpreter leaf paths).
#[inline(always)]
pub fn is_lazy_import(value: Value) -> bool {
    object_of(value).is_some_and(|object| header_type(object).has_flags(TypeFlags::LAZY_IMPORT))
}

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

/// Feeds a [`GeneratorSink`] from a generator in one driver activation (the vm runs the
/// generator's frame and hands each yielded value to the sink at its `yield`).
///
/// `None`, with nothing done, when the generator cannot be run that way (the caller then
/// iterates with `container::next`). Installed by the vm; [`crate::container::consume`]
/// calls it.
pub type GeneratorConsumeHook =
    fn(&mut Rt, Value, &mut dyn GeneratorSink) -> Option<PyResult<Consumed>>;

/// [`CapiHooks::c_dict_get`]: the dict in an extension instance's C dict slot, if the type
/// has one (`Some(None)` when the slot is empty).
pub type CDictGet = fn(&Rt, Gc<crate::cobject::CObject>) -> Option<Option<Gc<crate::dict::Dict>>>;

/// [`CapiHooks::c_dict_make`]: the dict in an extension instance's C dict slot, created when
/// empty; `Ok(None)` when the type has no slot.
pub type CDictMake =
    fn(&mut Rt, Gc<crate::cobject::CObject>) -> PyResult<Option<Gc<crate::dict::Dict>>>;

/// Optional attribute lookup on a module (`module, name`).
///
/// `Ok(None)` for a miss with nothing pending. Installed by the vm so that
/// [`crate::attribute::getattr_opt`] on a module resolves lazy imports in CPython's
/// suppressing mode; it handles modules only.
pub type ModuleGetattrOpt = fn(&mut Rt, Value, Value) -> PyResult<Option<Value>>;

/// The native-stack floor a native method called directly from bytecode may collect from
/// (`vm`'s innermost untraced driver floor), or null when it must scan the whole stack.
///
/// Installed by the vm; read only by bodies whose dispatch certified their call window
/// ([`crate::typeobj::NativeFn::OneArgWithFrameOrigin`] and its siblings), through
/// [`crate::buffer::ExportCounter::held_from_frame`]. It must not allocate, raise or run
/// Python.
pub type CallWindowFloor = fn(&Rt) -> *const u8;

/// Tells the JIT that an object compiled code depends on changed: a ready type got a new
/// version, or a dict marked with [`crate::dict::watch_keys_for_jit`] changed its keys.
///
/// Called with the runtime only shared: it must not allocate on the heap, run Python or
/// raise.
pub type JitDepHook = fn(&Rt, NonNull<GcHeader>, JitDepChange);

/// What changed in an object reported through [`JitDepHook`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JitDepChange {
    /// Anything a dependent may rely on: a type's version, a dict's key set or its storage
    /// (a key removed, a rebuild, a clear, a role change).
    Changed,
    /// Every entry of a dict is where it was, with its key and value, and only what was
    /// recorded about its keys changed: a key appended to its table, or a key's attributes
    /// (JavaScript descriptor metadata). Only what relied on the key set (a key's absence,
    /// an attribute) is out of date, not a load of an entry. The dict stays marked for the
    /// JIT.
    EntriesKept,
}

/// The globals of the innermost running Python code (CPython's `PyEval_GetGlobals`).
///
/// `None` when no Python frame runs. Installed by the builtins; never allocates or runs
/// Python.
pub type CallerGlobalsHook = fn(&Rt) -> Option<Gc<crate::dict::Dict>>;

/// `types.GenericAlias(origin, args)` (CPython's `Py_GenericAlias`), installed by the
/// builtins' generics so that `type[int]` works ([`crate::container::getitem`]).
pub type GenericAliasHook = fn(&mut Rt, Value, Value) -> PyResult<Value>;

/// Reports an exception that cannot be raised (`sys.unraisablehook`): `(exception instance,
/// object or None, message)`; an empty message means no message. Installed by the vm; see
/// [`Rt::report_unraisable`].
pub type UnraisableHook = fn(&mut Rt, Value, Value, &str);

/// Entry points into the interpreter, which lives in a crate above this one.
#[derive(Clone, Copy, Debug)]
pub struct Hooks {
    /// Runs any callable, Python functions included (`vm::call`, F5). It may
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
    /// One-byte `bytes` objects, filled on demand by `bytes::from_bytes`.
    pub single_bytes: [Value; 256],
    /// The shared JS BigInts from [`crate::int::SMALL_JS_BIGINT_MIN`] up, each created on
    /// first use.
    pub small_js_bigints: [Value; crate::int::SMALL_JS_BIGINTS],
    /// Decimal strings indexed by integer value: digit singletons, then strings filled on first use.
    pub small_int_strs: [Value; crate::string::SMALL_INT_STRS],
    /// A preallocated `MemoryError` instance, so materialising one never allocates (set by
    /// `exceptions::init`).
    pub memory_error: Value,
    /// Interned `file` keyword for traced `print` (set by the builtins I/O installer).
    pub print_file_keyword: Value,
    /// Interned `write`, the method `print` writes through (set by the builtins I/O installer).
    pub write_name: Value,
    /// Where `print` last found `sys.stdout`: the `sys` namespace's keys version and the
    /// entry index of `stdout` in it. While that nonzero version matches, the entry holds the
    /// current `sys.stdout` (owned by the builtins I/O module).
    pub stdout_entry: (u32, u32),
}

impl Singletons {
    /// Nothing created yet.
    const EMPTY: Self = Self {
        empty_str: Value::UNBOUND,
        empty_bytes: Value::UNBOUND,
        empty_tuple: Value::UNBOUND,
        latin1_chars: [Value::UNBOUND; 256],
        single_bytes: [Value::UNBOUND; 256],
        small_js_bigints: [Value::UNBOUND; crate::int::SMALL_JS_BIGINTS],
        small_int_strs: [Value::UNBOUND; crate::string::SMALL_INT_STRS],
        memory_error: Value::UNBOUND,
        print_file_keyword: Value::UNBOUND,
        write_name: Value::UNBOUND,
        stdout_entry: (0, 0),
    };

    /// Reports every singleton as a root.
    fn report(&self, roots: &mut Roots<'_>) {
        roots.values(&[
            self.empty_str,
            self.empty_bytes,
            self.empty_tuple,
            self.memory_error,
            self.print_file_keyword,
            self.write_name,
        ]);
        roots.values(&self.latin1_chars);
        roots.values(&self.single_bytes);
        roots.values(&self.small_js_bigints);
        roots.values(&self.small_int_strs);
    }
}

/// No methods: the table entry of builtin types whose module records none.
const NO_METHODS: &[MethodDef] = &[];

/// Object-runtime metadata and heap shared by all threads of an interpreter.
#[repr(C)]
pub struct RtShared {
    /// Canonical singletons and caches.
    pub consts: Singletons,
    /// The weak interned-string table (owned by `crate::intern`).
    pub interned: Interned,
    /// The `SipHash-1-3` key for `str` and `bytes` hashes; fixed for the runtime's lifetime.
    pub hash_key: [u64; 2],
    /// The third word of CPython's `_Py_HashSecret` (the `djbx33a` suffix, expat's `hashsalt`).
    ///
    /// Derived with [`Self::hash_key`] from the same seed. x2's hashes do not use it
    /// (`sys.hash_info.cutoff` is 0); the C API publishes it.
    pub hash_salt: u64,
    /// `sys.get_int_max_str_digits()`: the int↔decimal-string conversion limit.
    pub int_max_str_digits: usize,
    /// The configured CPU count, or `-1` to use the operating system’s counts.
    pub cpu_count: i32,

    /// The garbage-collected heap.
    pub(crate) heap: Heap,
    /// Interpreter entry points.
    hooks: Hooks,
    /// Builtin type objects.
    pub(crate) types: BuiltinTypes,
    /// Interpreter-provided traceback type, rooted here after registration.
    pub(crate) traceback_type: Option<Gc<Type>>,
    /// Interpreter-provided lazy-import type (PEP 810), rooted here after registration.
    pub(crate) lazy_import_type: Option<Gc<Type>>,
    /// Interned identifiers, indexed by [`Name`].
    pub(crate) names: [Value; Name::COUNT],
    /// The weak-reference table and callback queue ([`crate::weakref`]).
    pub(crate) weak: WeakTable,
    /// Every type's direct subclasses, held weakly ([`crate::subclasses`]).
    pub(crate) subclasses: Subclasses,
    /// The weak intrusive lists ([`crate::weaklist`]).
    pub(crate) weak_lists: crate::weaklist::WeakLists,
    /// The global method cache ([`crate::mro::lookup_cached`]).
    pub(crate) method_cache: MethodCache,
    /// Codec hooks and overridden error-handler names ([`crate::codec_registry`]).
    pub(crate) codecs: CodecState,
    /// Reusable code-point buffers of the text formatters ([`crate::format`]); code points
    /// only, never values.
    pub(crate) text_scratch: Vec<Vec<u32>>,
    /// The import hook, once `vm` installed it.
    import_hook: Option<ImportHook>,
    /// The generator-advance hook, once `vm` installed it.
    pub(crate) generator_next_hook: Option<GeneratorNextHook>,
    /// The generator-consume hook, once `vm` installed it.
    pub(crate) generator_consume_hook: Option<GeneratorConsumeHook>,
    pub(crate) module_getattr_opt: Option<ModuleGetattrOpt>,
    /// The call-window floor, once `vm` installed it ([`CallWindowFloor`]).
    pub(crate) call_window_floor: Option<CallWindowFloor>,
    pub(crate) generic_alias_hook: Option<GenericAliasHook>,
    pub(crate) caller_globals_hook: Option<CallerGlobalsHook>,
    pub(crate) foreign_doc_hook: Option<crate::typeobj::ForeignDocFn>,
    pub(crate) c_sequence_hook: Option<crate::number::CSequenceHook>,
    pub(crate) dict_watch_hook: Option<crate::dict::DictWatchHook>,
    /// The unraisable-exception hook, once `builtins` installed it.
    unraisable_hook: Option<UnraisableHook>,
    /// The warning hook ([`crate::warnings`]), once `builtins` installed it.
    pub(crate) warning_hook: Option<WarningHook>,
    /// The `-b` level, `sys.flags.bytes_warning` ([`Rt::set_bytes_warning`]).
    pub(crate) bytes_warning: u8,
    /// Method tables recorded by the type modules for typeops to install.
    pub(crate) builtin_methods: [&'static [MethodDef]; BuiltinType::COUNT],
    /// Content-size function per storage family, to locate trailing fields of any object.
    pub(crate) content_sizes: [Option<SizeFn>; 256],
    /// Size function per storage family of the content after an object's trailing fields.
    pub(crate) tail_sizes: [Option<SizeFn>; 256],
    /// Next type version tag; 0 once exhausted.
    pub(crate) next_type_version: u32,
    /// The C API's collector hooks and their state ([`Rt::set_capi_hooks`]); `None` until
    /// `crates/capi` binds itself to this runtime.
    capi: Option<(&'static CapiHooks, *mut ())>,
    /// Safe-point services of the C API that released C objects ([`Rt::capi_releases`]).
    capi_releases: u64,
    /// C-only cyclic garbage the C API found since last taken ([`Rt::note_capi_cyclic`]).
    capi_cyclic: usize,
    /// The JIT's dependency hook ([`Rt::set_jit_dep_hook`]).
    jit_dep_hook: Option<JitDepHook>,
    /// Literal layout IDs contain only owned spelling data, not GC edges.
    pub(crate) literal_shapes: crate::dict::ShapeIds,
    /// `Math.random` state for this JS realm, initialized when its globals are installed.
    /// Workers and isolated tests have separate runtimes; threads sharing one serialize access
    /// and publish updates through the interpreter GIL's mutex hand-off.
    pub js_random_state: [u64; 2],
    /// The last seed supplied to this realm's `Math.random` generator.
    pub js_random_seed: u32,
    /// The kinds defined above this crate that heap images admit ([`Rt::admit_image_kind`]).
    pub(crate) image_kinds: crate::image::AdmittedKinds,
}

/// The runtime context. See the module docs.
#[repr(C)]
pub struct Rt {
    /// The thread state handlers and slow paths see; the first field, so a `*mut Thread`
    /// handed out by `vm` points at the runtime.
    pub th: Thread,
    pub(crate) shared: SharedRt,
    /// The part that belongs to the thread running Python ([`RtLocal`]).
    pub(crate) local: RtLocal,
}

/// The GIL-protected shared object runtime of an executing thread.
pub(crate) struct SharedRt(NonNull<RtShared>);

impl SharedRt {
    #[inline]
    pub(crate) const fn get(&self) -> &RtShared {
        // SAFETY: the embedding holds the interpreter GIL and keeps the shared state live.
        unsafe { self.0.as_ref() }
    }

    #[inline]
    pub(crate) const fn get_mut(&mut self) -> &mut RtShared {
        // SAFETY: as above; the shared borrow may not cross a GIL release.
        unsafe { self.0.as_mut() }
    }
}

/// Object-runtime fields that belong to an individual thread.
pub struct RtLocal {
    /// Constructor argument of a lazily raised pending exception ([`crate::error`]).
    pub(crate) pending_arg: ErrArg,
    /// The exception the unwinder last chained, or `None` (cleared with the pending
    /// exception by [`Rt::clear_exception`]).
    pub(crate) last_annotated: Value,
    /// Native stack address the thread's recursion budget is measured from.
    native_stack_anchor: usize,
    /// Lowest native stack address deep Rust recursion may reach.
    native_stack_limit: usize,
    /// Objects whose `repr` is in progress, innermost last ([`Rt::repr_guard`]).
    repr_active: Vec<Value>,
    /// The value-stack base of the frame the running collector finalizer interrupted, null
    /// when none runs ([`Rt::enter_finalizer`]).
    finalizer_base: *const Value,
    /// Header address of the class a static type's C `tp_new` is constructing through a
    /// Python-level `__new__` ([`Rt::with_static_construction`]), 0 when none. An address,
    /// not a traced reference: the C caller holds the class while the mark is set.
    static_construction: usize,
}

impl RtLocal {
    /// The part of a thread that runs no Python yet, on the calling OS thread: nothing pending
    /// or in progress, and deep Rust recursion limited to `budget` bytes of native stack below
    /// the caller.
    pub fn new_for_current_thread(budget: usize) -> Self {
        let anchor = native_stack_position();
        Self {
            pending_arg: ErrArg::Empty,
            last_annotated: Value::NONE,
            native_stack_anchor: anchor,
            native_stack_limit: anchor.saturating_sub(budget),
            repr_active: Vec::new(),
            finalizer_base: core::ptr::null(),
            static_construction: 0,
        }
    }
}

impl RtShared {
    /// The interpreter's garbage-collected heap.
    #[inline]
    pub const fn heap(&self) -> &Heap {
        &self.heap
    }

    /// Offset of the Latin-1 singleton array for compiled code.
    pub const LATIN1_OFFSET: usize =
        offset_of!(Self, consts) + offset_of!(Singletons, latin1_chars);

    /// Initializes the shared state with an empty heap and no registered types yet.
    pub fn new(config: RtConfig, hooks: Hooks) -> Result<Self, HeapError> {
        Ok(Self::with_heap(config.hash_seed, hooks, Heap::new(config.heap)?))
    }

    /// The shared state over `heap`, with no registered types yet, its hash key from
    /// `hash_seed` (`PYTHONHASHSEED`; `None` picks a random key).
    fn with_heap(hash_seed: Option<u64>, hooks: Hooks, heap: Heap) -> Self {
        let secret = hash_secret(hash_seed);
        Self {
            consts: Singletons::EMPTY,
            interned: Interned::new(),
            hash_key: [secret[0], secret[1]],
            hash_salt: secret[2],
            int_max_str_digits: Rt::DEFAULT_INT_MAX_STR_DIGITS,
            cpu_count: -1,
            heap,
            hooks,
            types: BuiltinTypes::EMPTY,
            traceback_type: None,
            lazy_import_type: None,
            names: [Value::UNBOUND; Name::COUNT],
            weak: WeakTable::new(),
            subclasses: Subclasses::default(),
            weak_lists: crate::weaklist::WeakLists::default(),
            method_cache: MethodCache::new(),
            codecs: CodecState::default(),
            text_scratch: Vec::new(),
            import_hook: None,
            generator_next_hook: None,
            generator_consume_hook: None,
            module_getattr_opt: None,
            call_window_floor: None,
            generic_alias_hook: None,
            caller_globals_hook: None,
            foreign_doc_hook: None,
            c_sequence_hook: None,
            dict_watch_hook: None,
            unraisable_hook: None,
            warning_hook: None,
            bytes_warning: 0,
            builtin_methods: [NO_METHODS; BuiltinType::COUNT],
            content_sizes: [None; 256],
            tail_sizes: [None; 256],
            next_type_version: 1,
            capi: None,
            capi_releases: 0,
            capi_cyclic: 0,
            jit_dep_hook: None,
            literal_shapes: crate::dict::ShapeIds::default(),
            js_random_state: [0; 2],
            js_random_seed: 0,
            image_kinds: crate::image::AdmittedKinds::default(),
        }
    }
    /// Reports the interpreter-wide object-runtime roots, without any thread-local roots.
    ///
    /// # Safety
    /// `shared` is live; no root field is mutated while it is read.
    pub unsafe fn report_roots(shared: *const Self, roots: &mut Roots<'_>) {
        // SAFETY: the caller guarantees a live runtime; only these fields are read.
        let interpreter_types = unsafe { [(*shared).traceback_type, (*shared).lazy_import_type] };
        // SAFETY: the caller guarantees a live runtime; only these fields are borrowed.
        let (types, names, interned, consts, weak, method_cache) = unsafe {
            (
                &(*shared).types,
                &(*shared).names,
                &(*shared).interned,
                &(*shared).consts,
                &(*shared).weak,
                &(*shared).method_cache,
            )
        };
        for ty in types.iter() {
            roots.object(ty.as_ptr());
        }
        for ty in interpreter_types.into_iter().flatten() {
            roots.object(ty.as_ptr());
        }
        roots.values(names);
        interned.report(roots);
        consts.report(roots);
        weak.report(roots);
        method_cache.report(roots);
        // SAFETY: bounded transition templates are interpreter-wide roots under this GIL.
        unsafe { (*shared).literal_shapes.report(roots) };
        // SAFETY: as above; the C API state outlives its registration.
        if let Some((hooks, state)) = unsafe { (*shared).capi } {
            // SAFETY: `state` is the pointer the C API registered with these hooks.
            unsafe { (hooks.report_roots)(state, roots) };
        }
    }
}

// SAFETY: Rt contains its running, address-stable Thread as its first field.
unsafe impl abi::RootContext for Rt {
    #[inline]
    fn root_thread(&mut self) -> &mut Thread {
        self.thread_mut()
    }
}

/// Runs a rooted scratch scope, raising `MemoryError` if its heap fallback cannot be reserved.
#[inline]
pub fn try_rooted<R>(
    rt: &mut Rt,
    len: usize,
    body: impl FnOnce(&mut Rt, &mut abi::RootSlots<'_>) -> PyResult<R>,
) -> PyResult<R> {
    abi::try_rooted(rt, len, body)
        .unwrap_or_else(|_| Err(rt.raise(Exc::MemoryError, ErrArg::Empty)))
}

impl Rt {
    /// CPython's default `sys.get_int_max_str_digits()`.
    pub const DEFAULT_INT_MAX_STR_DIGITS: usize = 4300;

    /// Makes a thread-local runtime for a live interpreter.
    ///
    /// # Safety
    /// `shared` has its final address and outlives this runtime. The embedder serializes
    /// shared access under its GIL, and installs the thread links after placement.
    pub unsafe fn new(th: Thread, shared: NonNull<RtShared>, native_stack_bytes: usize) -> Self {
        Self {
            th,
            shared: SharedRt(shared),
            local: RtLocal::new_for_current_thread(native_stack_bytes),
        }
    }

    /// The interpreter's object runtime, for access under its GIL.
    #[inline(always)]
    pub const fn shared(&self) -> &RtShared {
        self.shared.get()
    }

    /// The interpreter's object runtime, exclusively borrowed until the next Python call.
    #[inline(always)]
    pub const fn shared_mut(&mut self) -> &mut RtShared {
        self.shared.get_mut()
    }

    /// Opaque address of the interpreter owning the shared runtime.
    #[inline(always)]
    pub const fn interpreter_ptr(&self) -> *mut () {
        self.shared.0.as_ptr().cast()
    }

    /// Anchors this runtime's recursion budget on the calling OS thread.
    pub fn bind_current_thread(&mut self, native_stack_bytes: usize) {
        self.anchor_native_stack(native_stack_bytes);
    }

    /// Links the ABI thread in a runtime that has reached its final address.
    ///
    /// # Safety
    /// `rt` must be live, exclusively accessible and never move again. `vm` is null for
    /// object-only embedders, or points to the live VM context owning `rt`.
    pub const unsafe fn link_thread(rt: *mut Self, vm: *mut ()) {
        // SAFETY: the runtime is placed; its thread and shared state stay at these addresses.
        unsafe {
            Thread::link(&raw mut (*rt).th, rt.cast(), vm, (*rt).interpreter_ptr());
        }
    }

    /// The ABI thread this runtime uses for frame state and extra roots.
    #[inline(always)]
    pub const fn thread(&self) -> &Thread {
        &self.th
    }

    /// The ABI thread, mutably, for updating local frame state or the root list.
    #[inline(always)]
    pub const fn thread_mut(&mut self) -> &mut Thread {
        &mut self.th
    }

    /// The thread pointer passed to handlers and slow paths.
    #[inline(always)]
    pub const fn thread_ptr(&mut self) -> *mut Thread {
        &raw mut self.th
    }

    /// Bytes of native stack the caller may still use before deep Rust recursion raises
    /// `RecursionError` ([`Rt::check_native_stack`]).
    #[inline]
    pub fn native_stack_budget(&self) -> usize {
        native_stack_position().saturating_sub(self.local.native_stack_limit)
    }

    /// Re-anchors the native-recursion guard at the caller with `budget` bytes below it: an
    /// interpreter entered on an OS stack another interpreter already uses inherits that
    /// interpreter's remaining budget (docs/design/subinterpreters.md §8).
    pub fn anchor_native_stack(&mut self, budget: usize) {
        let anchor = native_stack_position();
        self.local.native_stack_anchor = anchor;
        self.local.native_stack_limit = anchor.saturating_sub(budget);
    }

    /// Registers and roots the interpreter's lazy-import type (`types.LazyImportType`) once.
    pub fn set_lazy_import_type(&mut self, ty: Gc<Type>) {
        assert!(
            self.shared.get_mut().lazy_import_type.is_none(),
            "lazy import type already registered"
        );
        ty.flags.set(ty.flags().union(TypeFlags::LAZY_IMPORT));
        self.shared.get_mut().lazy_import_type = Some(ty);
    }

    /// True when `value` is a lazy-import object (its type is the registered lazy-import
    /// type); false before registration.
    #[inline(always)]
    pub fn is_lazy_import(&self, value: Value) -> bool {
        is_lazy_import(value)
    }

    /// Registers and roots the interpreter's traceback type once, after its type is ready.
    pub fn set_traceback_type(&mut self, ty: Gc<Type>) {
        assert!(
            self.shared.get_mut().traceback_type.is_none(),
            "traceback type already registered"
        );
        self.shared.get_mut().traceback_type = Some(ty);
    }

    /// The runtime a `*mut Thread` from `vm` belongs to.
    ///
    /// # Safety
    /// `th` is live and linked to a runtime by [`Self::link_thread`], and no other
    /// reference to that runtime is used while the result is.
    #[inline(always)]
    pub const unsafe fn from_thread<'a>(th: *mut Thread) -> &'a mut Self {
        // SAFETY: the caller guarantees a live thread with an exclusively accessible runtime.
        unsafe { &mut *(*th).runtime().cast::<Self>() }
    }

    /// The runtime linked to a thread, for slow paths that only read it.
    ///
    /// # Safety
    /// `th` is live and linked to a runtime by [`Self::link_thread`]; the runtime must not
    /// be mutated while the returned reference is in use, except through interior mutability.
    #[inline(always)]
    pub const unsafe fn from_thread_ref<'a>(th: *const Thread) -> &'a Self {
        // SAFETY: the caller guarantees a live thread with a readable runtime.
        unsafe { &*(*th).runtime().cast::<Self>() }
    }

    /// The heap.
    #[inline]
    pub const fn heap(&self) -> &Heap {
        &self.shared.get().heap
    }

    /// The heap, mutably: root-source installation, stress toggles, verification.
    #[inline]
    pub const fn heap_mut(&mut self) -> &mut Heap {
        &mut self.shared.get_mut().heap
    }

    /// Runs a full collection now.
    pub fn collect(&mut self) {
        self.shared.get_mut().heap.collect();
    }

    /// Calls `callable(*args)` through the interpreter's call hook.
    #[inline]
    pub fn call(&mut self, callable: Value, args: &[Value]) -> PyResult<Value> {
        (self.shared.get_mut().hooks.call)(self, callable, args, Value::NONE)
    }

    /// Calls `callable` with keyword arguments; see [`CallHook`] for the argument layout.
    #[inline]
    pub fn call_kw(&mut self, callable: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
        (self.shared.get_mut().hooks.call)(self, callable, args, kwnames)
    }

    /// Raises `RecursionError` when deep Rust recursion is about to exhaust the native stack.
    /// `context` completes the message, as in `" while getting the repr of an object"`.
    ///
    /// Every Rust function that recurses on the structure of Python objects (`repr`, `==`,
    /// `hash` of nested containers, …) calls this once per level.
    #[inline]
    pub fn check_native_stack(&mut self, context: &'static str) -> PyResult<()> {
        self.check_native_stack_with(context, |_| None)
    }

    /// Checks the same native-stack budget as [`Self::check_native_stack`]. A language
    /// runtime can supply its own exception on overflow, or return `None` for the Python error.
    #[inline]
    pub fn check_native_stack_with(
        &mut self,
        context: &'static str,
        raise: impl FnOnce(&mut Self) -> Option<crate::Raised>,
    ) -> PyResult<()> {
        let Some(used) = self.native_stack_overflow() else {
            return Ok(());
        };
        cold_path();
        Err(raise(self).unwrap_or_else(|| self.raise(
            Exc::RecursionError,
            format_args!("Stack overflow (used {used} kB){context}"),
        )))
    }

    /// Native stack use in KiB when below the recursion guard, otherwise `None`.
    #[inline]
    pub fn native_stack_overflow(&self) -> Option<usize> {
        let here = native_stack_position();
        (here < self.local.native_stack_limit)
            .then(|| self.local.native_stack_anchor.saturating_sub(here) / 1024)
    }

    /// Runs `body` as the `repr` of `object` unless that repr is already in progress further
    /// up (a self-containing container), in which case it returns `Ok(None)` and the caller
    /// writes `[...]`, `{...}` or `...` instead (CPython's `Py_ReprEnter`).
    pub fn repr_guard(
        &mut self,
        object: Value,
        body: impl FnOnce(&mut Self) -> PyResult<Value>,
    ) -> PyResult<Option<Value>> {
        if self.local.repr_active.contains(&object) {
            return Ok(None);
        }
        self.check_native_stack(" while getting the repr of an object")?;
        self.local.repr_active.push(object);
        let result = body(self);
        let finished = self.local.repr_active.pop();
        debug_assert_eq!(finished, Some(object), "repr guard stack out of order");
        result.map(Some)
    }

    /// `Py_ReprEnter`: true when a repr of `object` is already in progress (nothing is
    /// pushed); otherwise pushes `object` and returns false.
    pub fn repr_enter(&mut self, object: Value) -> bool {
        if self.local.repr_active.contains(&object) {
            return true;
        }
        self.local.repr_active.push(object);
        false
    }

    /// `Py_ReprLeave`: removes the innermost in-progress entry for `object`; nothing when
    /// absent.
    pub fn repr_leave(&mut self, object: Value) {
        if let Some(index) = self
            .local
            .repr_active
            .iter()
            .rposition(|&value| value == object)
        {
            self.local.repr_active.remove(index);
        }
    }

    /// Reports every value the runtime holds to the collector; the embedder's
    /// [`gc::RootSource::report`] calls it.
    ///
    /// Covers the pending exception, the thread's registered extra roots, the builtin types,
    /// interned names, singletons, the traceback and lazy-import types, in-progress reprs and
    /// the queued weak-reference callbacks. Not the weak tables. The value stack is the
    /// embedder's.
    ///
    /// # Safety
    /// `rt` points at a live runtime. It may be called while a `&mut Rt` is suspended inside
    /// an allocation; it only reads fields that allocation does not touch.
    pub unsafe fn report_roots(rt: *const Self, roots: &mut Roots<'_>) {
        // SAFETY: the caller guarantees a live runtime; neither root walker touches the heap.
        unsafe {
            Self::report_local_roots(rt, roots);
            RtShared::report_roots((*rt).shared.0.as_ptr(), roots);
        }
    }

    /// Reports the roots of the ABI thread and its object-runtime locals.
    ///
    /// # Safety
    /// `rt` and its linked root ranges are live and cannot mutate during the scan.
    pub unsafe fn report_local_roots(rt: *const Self, roots: &mut Roots<'_>) {
        // SAFETY: the caller guarantees both fields and all linked root ranges are live.
        unsafe { Self::report_thread_roots(&raw const (*rt).local, &raw const (*rt).th, roots) };
    }

    /// Reports the values one thread's part of the runtime holds: the pending exception and
    /// its lazy argument, the thread's registered extra roots and its in-progress reprs.
    /// [`Rt::report_roots`] covers the running thread; the embedder calls this for each parked
    /// thread's saved copies (docs/design/threads.md §6.2).
    ///
    /// # Safety
    /// `local` and `th` point at live values nothing mutates during the call, and every root
    /// range linked from `th` is live.
    pub unsafe fn report_thread_roots(
        local: *const RtLocal,
        th: *const Thread,
        roots: &mut Roots<'_>,
    ) {
        // SAFETY: caller contract.
        let (local, th) = unsafe { (&*local, &*th) };
        roots.value(th.exc);
        roots.value(local.last_annotated);
        // SAFETY: caller contract; reporting only reads the scratch slots.
        unsafe { th.report_scratch_roots(|scratch| roots.values(scratch)) };
        let mut node = th.extra_roots();
        while !node.is_null() {
            // SAFETY: linked root ranges stay valid until unlinked, and cover `len` values.
            let range = unsafe { &*node };
            // SAFETY: as above.
            roots.values(unsafe { slice::from_raw_parts(range.start(), range.len()) });
            node = range.next();
        }
        if let Some(value) = local.pending_arg.value() {
            roots.value(value);
        }
        roots.values(&local.repr_active);
    }

    /// Clears entries for dead objects from the runtime's weak tables; the embedder's
    /// [`gc::RootSource::sweep_weak`] calls it, after marking and before anything is freed.
    ///
    /// Interned strings: dead entries are dropped. Weak references: see
    /// [`crate::weakref`]; dead references are dropped, live ones to dead referents are
    /// cleared and their callbacks queued, raising `Thread::POLL_WEAKREF`.
    /// Weak intrusive lists: dead members are unlinked ([`crate::weaklist`]).
    ///
    /// # Safety
    /// As for [`Rt::report_roots`]; only the two tables and `th.poll` (atomic) are touched.
    pub unsafe fn sweep_weak(rt: *mut Self, liveness: &Liveness<'_>) {
        // SAFETY: the caller guarantees a live runtime; only these fields are borrowed.
        let (interned, weak, subclasses, weak_lists, th) = unsafe {
            let shared = (*rt).shared.0.as_ptr();
            (
                &mut (*shared).interned,
                &mut (*shared).weak,
                &mut (*shared).subclasses,
                &mut (*shared).weak_lists,
                &(*rt).th,
            )
        };
        interned.sweep(liveness);
        weak.sweep(liveness, th);
        subclasses.sweep(liveness);
        weak_lists.sweep(liveness);
    }

    /// The runtime's part of `RootSource::sweep_after_finalizers`: the C API drops the
    /// bindings of objects that died, judged after finalizers resurrected what they reach
    /// (a dead `__del__` object may still use a C object it holds).
    ///
    /// # Safety
    /// As [`Rt::sweep_weak`].
    pub unsafe fn sweep_after_finalizers(rt: *mut Self, liveness: &Liveness<'_>) {
        // SAFETY: the caller guarantees a live runtime; the C API state outlives its
        // registration.
        if let Some((hooks, state)) = unsafe { (*(*rt).shared.0.as_ptr()).capi } {
            // SAFETY: as above; `state` is the pointer the C API registered with these hooks.
            unsafe { (hooks.sweep_weak)(state, liveness, &(*rt).th) };
        }
    }

    /// Installs the generator-advance hook (`vm`, at startup).
    pub const fn set_generator_next_hook(&mut self, hook: GeneratorNextHook) {
        self.shared.get_mut().generator_next_hook = Some(hook);
    }

    /// Installs the generator-consume hook (`vm`, at startup).
    pub const fn set_generator_consume_hook(&mut self, hook: GeneratorConsumeHook) {
        self.shared.get_mut().generator_consume_hook = Some(hook);
    }

    /// Installs (`Some`) or removes (`None`) the C API's docstring reader for C definitions
    /// (see [`crate::typeobj::ForeignDocFn`]).
    pub const fn set_foreign_doc_hook(&mut self, hook: Option<crate::typeobj::ForeignDocFn>) {
        self.shared.get_mut().foreign_doc_hook = hook;
    }

    /// Installs (`Some`) or removes (`None`) the C API's sequence-slot runner (see
    /// [`crate::number::CSequenceHook`]).
    pub const fn set_c_sequence_hook(&mut self, hook: Option<crate::number::CSequenceHook>) {
        self.shared.get_mut().c_sequence_hook = hook;
    }

    /// Installs the reader of the calling code's globals (the builtins, at startup).
    pub const fn set_caller_globals_hook(&mut self, hook: CallerGlobalsHook) {
        self.shared.get_mut().caller_globals_hook = Some(hook);
    }

    /// The globals of the innermost running Python code (`PyEval_GetGlobals`); `None`
    /// before the hook is installed or when no Python frame runs.
    pub fn caller_globals(&self) -> Option<Gc<crate::dict::Dict>> {
        self.shared
            .get()
            .caller_globals_hook
            .and_then(|hook| hook(self))
    }

    /// Installs the generic-alias constructor (the builtins' generics, at startup).
    pub const fn set_generic_alias_hook(&mut self, hook: GenericAliasHook) {
        self.shared.get_mut().generic_alias_hook = Some(hook);
    }

    /// Installs the call-window floor ([`CallWindowFloor`]; `vm`, at startup).
    pub const fn set_call_window_floor(&mut self, hook: CallWindowFloor) {
        self.shared.get_mut().call_window_floor = Some(hook);
    }

    /// The floor a native method certified as called from a bytecode call window may
    /// collect from ([`CallWindowFloor`]); null when there is none or no hook is installed.
    pub fn call_window_floor(&self) -> *const u8 {
        self.shared
            .get()
            .call_window_floor
            .map_or(core::ptr::null(), |floor| floor(self))
    }

    /// Installs the optional module attribute lookup (`vm`, at startup).
    pub const fn set_module_getattr_opt(&mut self, hook: ModuleGetattrOpt) {
        self.shared.get_mut().module_getattr_opt = Some(hook);
    }

    /// Installs the import hook (`vm`, after bootstrap).
    pub const fn set_import_hook(&mut self, hook: ImportHook) {
        self.shared.get_mut().import_hook = Some(hook);
    }

    /// Whether the import hook is installed (the vm does so after bootstrap).
    pub const fn has_import_hook(&self) -> bool {
        self.shared.get().import_hook.is_some()
    }

    /// Imports the module `name` (absolute, dotted) through the import hook, for runtime code
    /// that needs a Python module (`object.__reduce_ex__` imports `copyreg`). Without a hook,
    /// raises `ModuleNotFoundError: No module named '<name>'`.
    pub fn import_module(&mut self, name: &'static str) -> PyResult<Value> {
        let Some(hook) = self.shared.get_mut().import_hook else {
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
        self.shared.get_mut().unraisable_hook = Some(hook);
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
        if let Some(hook) = self.shared.get_mut().unraisable_hook {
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
/// every supported target. The stack pointer itself where it can be read, which every native
/// entry into the interpreter checks; a local's address elsewhere.
#[inline(always)]
fn native_stack_position() -> usize {
    cfg_select! {
        target_arch = "aarch64" => {
            let sp: usize;
            // SAFETY: reads the stack pointer into a register; touches no memory or flags.
            unsafe { core::arch::asm!("mov {}, sp", out(reg) sp, options(nomem, nostack, preserves_flags)) };
            sp
        }
        target_arch = "x86_64" => {
            let sp: usize;
            // SAFETY: as above.
            unsafe { core::arch::asm!("mov {}, rsp", out(reg) sp, options(nomem, nostack, preserves_flags)) };
            sp
        }
        _ => {
            #[inline(never)]
            fn marker() -> usize {
                let marker = 0_u8;
                core::hint::black_box(&raw const marker).addr()
            }
            marker()
        }
    }
}

/// The 24 bytes of CPython's `_Py_HashSecret`, as `_Py_HashRandomization_Init` derives them.
///
/// All zero for `PYTHONHASHSEED=0`, the bytes of `lcg_urandom(seed)` (read as three
/// little-endian words) for another seed, random otherwise. The first two words are the
/// SipHash key, so `hash()` of str and bytes matches CPython's; the third is the `djbx33a`
/// suffix and expat salt word.
fn hash_secret(seed: Option<u64>) -> [u64; 3] {
    match seed {
        Some(0) => [0; 3],
        Some(seed) => {
            let mut state = seed as u32;
            let mut words = [0_u64; 3];
            for word in &mut words {
                let mut bytes = [0_u8; 8];
                for byte in &mut bytes {
                    state = state.wrapping_mul(214_013).wrapping_add(2_531_011);
                    *byte = (state >> 16) as u8;
                }
                *word = u64::from_le_bytes(bytes);
            }
            words
        }
        None => {
            let random = RandomState::new();
            [random.hash_one(0_u64), random.hash_one(1_u64), random.hash_one(2_u64)]
        }
    }
}

/// The runtime hooks of the C API (`crates/capi`, `docs/contracts/capi.md` §10).
///
/// The C API registers one static record with [`Rt::set_capi_hooks`]; the runtime calls it from
/// [`Rt::report_roots`], [`Rt::sweep_weak`], [`Rt::service_capi`] and the finalizer dispatch of
/// [`crate::cobject`]. `state` is the pointer registered with the record.
pub struct CapiHooks {
    /// Counted C references to a heap value's existing mortal mirror, or zero when absent.
    /// Excludes the binding's synthetic reference and borrow pins. Used by `sys.getrefcount`.
    pub c_refcount: fn(Value) -> u32,
    /// Reports the x2 values C code holds references to, after the runtime's own roots. Must
    /// not allocate, collect or run Python.
    pub report_roots: unsafe fn(state: *mut (), roots: &mut Roots<'_>),
    /// Drops the C API's references to objects that died in this collection, after the
    /// runtime's weak tables. Must not allocate on the heap, collect or run Python.
    pub sweep_weak: unsafe fn(state: *mut (), liveness: &Liveness<'_>, th: &Thread),
    /// Safe-point work: releases C objects whose x2 objects died. May run C and Python code.
    ///
    /// Returns whether it released any C object: their deallocation may have dropped the
    /// last references to x2 objects, which only the next collection can free.
    pub service: fn(&mut Rt) -> bool,
    /// Runs the C deallocator of an object with a C payload the collector found dead: an
    /// extension instance's companion, or a value the C API registered for finalization (an
    /// instance of a Python subclass of a C type, so its class outlives its C deallocator, as
    /// in CPython). Called for every finalized value that is not a memoryview; a value
    /// without such a payload needs nothing.
    pub finalize: fn(&mut Rt, Value),
    /// The dict in the C dict slot of an extension instance whose type has
    /// `tp_dictoffset > 0`, without allocating: `None` when the type has no C dict slot (the
    /// companion's dict field applies), `Some(None)` when the slot is empty.
    pub c_dict_get: CDictGet,
    /// The dict in the C dict slot, created and stored there when empty: `Ok(None)` when the
    /// type has no C dict slot.
    pub c_dict_make: CDictMake,
    /// Replaces (`Some`) or empties (`None`) the C dict slot: `Ok(false)` when the type has
    /// none.
    pub set_c_dict: fn(&mut Rt, Gc<crate::cobject::CObject>, Option<Value>) -> PyResult<bool>,
    /// Constructs an int subtype with its extension-defined allocator.
    pub new_c_long: fn(&mut Rt, Gc<Type>, Value) -> PyResult<Value>,
}

impl Rt {
    /// Binds the C API to this runtime: `hooks` with its `state` pointer, which must stay valid
    /// until [`Rt::clear_capi_hooks`] or the runtime's end.
    pub const fn set_capi_hooks(&mut self, hooks: &'static CapiHooks, state: *mut ()) {
        self.shared.get_mut().capi = Some((hooks, state));
    }

    /// Unbinds the C API (its teardown).
    pub const fn clear_capi_hooks(&mut self) {
        self.shared.get_mut().capi = None;
    }

    /// The state pointer registered with the C API hooks, or null when none are bound.
    pub const fn capi_state(&self) -> *mut () {
        match self.shared.get().capi {
            Some((_, state)) => state,
            None => core::ptr::null_mut(),
        }
    }

    /// The registered C API hooks, if any.
    pub const fn capi_hooks(&self) -> Option<&'static CapiHooks> {
        match self.shared.get().capi {
            Some((hooks, _)) => Some(hooks),
            None => None,
        }
    }

    /// Runs the C API's safe-point service when it is bound and no exception is pending; the
    /// collector-queue service calls this after the finalizers.
    pub fn service_capi(&mut self) {
        if let Some((hooks, _)) = self.shared.get_mut().capi
            && !self.is_pending()
            && (hooks.service)(self)
        {
            self.shared.get_mut().capi_releases += 1;
        }
    }

    /// Marks the start of a finalizer the collector queued (`__del__`, a native or C
    /// finalizer), interrupting the frame that runs now; returns what
    /// [`Rt::leave_finalizer`] restores.
    pub const fn enter_finalizer(&mut self) -> *const Value {
        let previous = self.local.finalizer_base;
        self.local.finalizer_base = self.th.base.cast_const();
        previous
    }

    /// Runs `body` with `class` marked as the class a static type's C `tp_new` constructs:
    /// the C API runs a static type's Python-level `__new__` (a builtin written in Python,
    /// such as `datetime`'s) for `Base->tp_new(class, ...)`, and the `object.__new__(class)`
    /// that body makes plays CPython's `type->tp_alloc`, which has no static-base safety
    /// check (`descr::call_new`). The previous mark is restored afterwards (nested
    /// constructions), whatever `body` returns.
    pub fn with_static_construction<R>(
        &mut self,
        class: Gc<Type>,
        body: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let mark = class.header_ptr().as_ptr().addr();
        let previous = core::mem::replace(&mut self.local.static_construction, mark);
        let result = body(self);
        self.local.static_construction = previous;
        result
    }

    /// True while [`Rt::with_static_construction`] marks `class`.
    pub fn in_static_construction(&self, class: Gc<Type>) -> bool {
        self.local.static_construction == class.header_ptr().as_ptr().addr()
    }

    /// Marks the end of the finalizer [`Rt::enter_finalizer`] started.
    pub const fn leave_finalizer(&mut self, previous: *const Value) {
        self.local.finalizer_base = previous;
    }

    /// The value-stack base of the innermost frame a running finalizer interrupted; null when
    /// no finalizer runs.
    ///
    /// A frame whose base is at or below it belongs to code the collector interrupted: a
    /// warning the finalizer issues must not write that code's `__warningregistry__` (its
    /// globals may be under iteration), as CPython, which finalizes when the last reference
    /// drops, never interrupts unrelated code.
    pub const fn finalizer_frame(&self) -> *const Value {
        self.local.finalizer_base
    }

    /// Installs the JIT's dependency hook (the JIT engine, when it starts).
    pub const fn set_jit_dep_hook(&mut self, hook: JitDepHook) {
        self.shared.get_mut().jit_dep_hook = Some(hook);
    }

    /// Reports to the JIT that `object` changed (see [`JitDepHook`]); nothing without a hook.
    #[inline]
    pub fn jit_dep_changed(&self, object: NonNull<GcHeader>) {
        if let Some(hook) = self.shared.get().jit_dep_hook {
            report_jit_dep(self, hook, object, JitDepChange::Changed);
        }
    }

    /// Reports to the JIT that the keys of the dict `object` changed without moving any
    /// entry ([`JitDepChange::EntriesKept`]); nothing without a hook.
    #[inline]
    pub fn jit_dep_entries_kept(&self, object: NonNull<GcHeader>) {
        if let Some(hook) = self.shared.get().jit_dep_hook {
            report_jit_dep(self, hook, object, JitDepChange::EntriesKept);
        }
    }

    /// How many C API safe-point services released C objects so far: an explicit
    /// `gc.collect()` collects again while this grows, because each released C object may
    /// have held the last reference to x2 objects.
    pub const fn capi_releases(&self) -> u64 {
        self.shared.get().capi_releases
    }

    /// Counts `found` C objects of cycles that only C references held (no x2 object to
    /// count), found by the C API after a major collection, for `gc.collect()`'s result.
    pub const fn note_capi_cyclic(&mut self, found: usize) {
        self.shared.get_mut().capi_cyclic += found;
    }

    /// The C-only cyclic garbage counted since the previous call ([`Rt::note_capi_cyclic`]).
    pub fn take_capi_cyclic(&mut self) -> usize {
        core::mem::take(&mut self.shared.get_mut().capi_cyclic)
    }
}

/// The out-of-line call of [`Rt::jit_dep_changed`].
#[cold]
#[inline(never)]
fn report_jit_dep(rt: &Rt, hook: JitDepHook, object: NonNull<GcHeader>, change: JitDepChange) {
    hook(rt, object, change);
}
