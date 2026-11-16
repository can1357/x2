//! The runtime fixture shared by every `objects` test crate (`mod support;`).
//!
//! [`Runtime`] owns a bootstrapped [`Rt`] on a fresh heap whose root source reports the
//! runtime's roots, with a call hook that runs every callable except Python functions (no
//! `vm` exists below this crate). It dereferences to `Rt`, so a test reads
//! `let mut runtime = Runtime::new(); let rt = &mut *runtime;`.
//!
//! Environment:
//!
//! - `X2_GC_STRESS=1` collects at every allocation and runs the heap verifier when each
//!   runtime is dropped. Gate 2 runs the suite once without and once with it.
//! - `X2_GC_VERIFY=1` turns on the heap's verify mode (the verifier around every minor
//!   collection, marking slice and remark, which catches a missing write barrier as an
//!   unrecorded old-to-young edge) and runs the verifier at drop. Combine it with
//!   `X2_GC_STRESS=1` for a verified collection at every allocation.

#![allow(
    dead_code,
    reason = "every test crate includes this module and uses a different subset of it"
)]

use core::hint::black_box;
use core::ops::{Deref, DerefMut};
use core::ptr::{NonNull, null_mut};
use std::{env, thread};

use abi::{RootRange, Thread, Value};
use gc::{HeapConfig, Liveness, RootSource, Roots};
use objects::call::call;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, Hooks, MethodDef, NativeFn, PyResult, Rt, RtConfig, descr, list,
    tuple, typeops,
};

/// Address space each test heap reserves.
const TEST_RESERVE_BYTES: usize = 4 << 30;

/// Native stack a test runtime may use before deep recursion raises `RecursionError`; test
/// threads have 2 MiB unless spawned with more.
pub const DEFAULT_NATIVE_STACK_BYTES: usize = 1 << 20;

/// True when the environment variable `name` is set to `1`.
fn flag(name: &str) -> bool {
    env::var_os(name).is_some_and(|value| value == "1")
}

/// True when `X2_GC_STRESS=1`: every allocation collects.
pub fn stress_mode() -> bool {
    flag("X2_GC_STRESS")
}

/// The fixture's root source: the runtime's own roots (it has no value stack).
struct FixtureRoots {
    rt: *mut Rt,
}

impl RootSource for FixtureRoots {
    fn report(&mut self, roots: &mut Roots<'_>) {
        // SAFETY: the fixture keeps the runtime alive and in place while this source is
        // installed.
        unsafe { Rt::report_roots(self.rt, roots) };
    }

    fn sweep_weak(&mut self, liveness: &Liveness<'_>) {
        // SAFETY: as above.
        unsafe { Rt::sweep_weak(self.rt, liveness) };
    }
}

/// The call hook of a runtime without an interpreter: Python functions cannot run, every
/// other callable goes back to [`objects::call::call`].
fn call_hook(rt: &mut Rt, callable: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    if callable.is_func() {
        return Err(rt.raise(
            Exc::SystemError,
            "Python functions cannot run in the objects test fixture",
        ));
    }
    call(rt, callable, args, kwnames)
}

/// A bootstrapped runtime for one test; see the module docs.
pub struct Runtime {
    rt: Box<Rt>,
    /// Owned here so the heap's root-source pointer stays valid; never read directly.
    roots: Box<FixtureRoots>,
    verify: bool,
}

impl Runtime {
    /// A runtime with the default native-stack budget.
    pub fn new() -> Self {
        Self::with_native_stack(DEFAULT_NATIVE_STACK_BYTES)
    }

    /// A runtime that raises `RecursionError` after `native_stack_bytes` of Rust recursion;
    /// use it on threads spawned with a bigger stack.
    pub fn with_native_stack(native_stack_bytes: usize) -> Self {
        let stress = stress_mode();
        let config = RtConfig {
            heap: HeapConfig {
                reserve_bytes: TEST_RESERVE_BYTES,
                stress,
                verify: flag("X2_GC_VERIFY"),
                ..HeapConfig::default()
            },
            native_stack_bytes,
            hash_seed: Some(0),
        };
        let thread = Thread::new(null_mut(), null_mut());
        let rt = Rt::new(thread, config, Hooks { call: call_hook }).expect("test heap");
        let mut rt = Box::new(rt);
        let mut roots = Box::new(FixtureRoots { rt: &raw mut *rt });
        let source: NonNull<dyn RootSource> = NonNull::from(&mut *roots);
        // SAFETY: `roots` and the runtime it points at are boxed (stable addresses) and live
        // as long as the fixture, whose `Drop` uninstalls the source first.
        unsafe { rt.heap_mut().set_root_source(Some(source)) };
        let mut runtime = Self {
            rt,
            roots,
            verify: stress || flag("X2_GC_VERIFY"),
        };
        assert!(
            runtime.rt.bootstrap().is_ok(),
            "bootstrap failed: {}",
            describe_pending(&runtime.rt)
        );
        runtime
    }

    /// A runtime whose import hook provides stand-in `copyreg` and `builtins` modules, for
    /// tests of pickling support (`object.__reduce_ex__`, `__getstate__`, descriptor
    /// `__reduce__`), since no interpreter exists to import the real ones:
    ///
    /// - `copyreg.__newobj__` and `copyreg.__newobj_ex__` are the marker strings
    ///   `"copyreg.__newobj__"` / `"copyreg.__newobj_ex__"`;
    /// - `copyreg._reduce_ex(obj, protocol)` returns `("copyreg._reduce_ex", protocol)`;
    /// - `copyreg._slotnames(cls)` returns `[]` (give a class `__slotnames__` to test slots);
    /// - `builtins.getattr` is the marker string `"builtins.getattr"`.
    ///
    /// Any other module raises `ImportError: No module named 'name'`.
    pub fn with_pickle_imports() -> Self {
        let mut runtime = Self::new();
        runtime.rt.set_import_hook(pickle_import_hook);
        runtime
    }

    /// Unwraps a result, panicking with the pending exception if it is an error.
    #[track_caller]
    pub fn ok<T>(&mut self, result: PyResult<T>) -> T {
        if let Ok(value) = result {
            value
        } else {
            let pending = describe_pending(&self.rt);
            self.rt.clear_exception();
            panic!("unexpected exception: {pending}");
        }
    }

    /// Asserts that `result` raised an instance of `exc` and clears it.
    #[track_caller]
    pub fn expect_err<T>(&mut self, result: PyResult<T>, exc: Exc) {
        assert!(
            result.is_err(),
            "expected {exc:?}, but the operation succeeded"
        );
        assert!(
            self.rt.pending_matches(exc),
            "expected {exc:?}, got {}",
            describe_pending(&self.rt)
        );
        self.rt.clear_exception();
    }

    /// Runs the heap verifier now; panics on a broken invariant.
    #[track_caller]
    pub fn verify_heap(&self) {
        if let Err(error) = self.rt.heap().verify() {
            panic!("heap verifier: {error}");
        }
    }
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

impl Deref for Runtime {
    type Target = Rt;

    fn deref(&self) -> &Rt {
        &self.rt
    }
}

impl DerefMut for Runtime {
    fn deref_mut(&mut self) -> &mut Rt {
        &mut self.rt
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if self.verify && !thread::panicking() {
            self.verify_heap();
        }
        // SAFETY: removing the source is always allowed; `roots` dies after this.
        unsafe { self.rt.heap_mut().set_root_source(None) };
    }
}

/// `"TypeError: message"` for the pending exception, without running Python code.
pub fn describe_pending(rt: &Rt) -> String {
    let Some(class) = rt.exception_class() else {
        return String::from("no exception pending");
    };
    match rt.pending_arg() {
        ErrArg::Static(text) => format!("{}: {text}", class.display_name()),
        ErrArg::Text(text) => format!("{}: {text}", class.display_name()),
        ErrArg::Empty | ErrArg::Value(_) | ErrArg::Args(_) => class.display_name().to_string(),
    }
}

/// Runs `body` with `len` value slots registered as GC roots (rule G1): values a test keeps
/// in Rust memory across allocations go there. The slots start as `None`.
pub fn with_roots<R>(rt: &mut Rt, len: usize, body: impl FnOnce(&mut Rt, &mut [Value]) -> R) -> R {
    let mut slots = vec![Value::NONE; len];
    let mut range = RootRange::new(slots.as_ptr(), len);
    // SAFETY: `range` stays on this frame until unlinked, and `slots` is never resized, so
    // the covered memory stays put.
    unsafe { rt.th.link_roots(&raw mut range) };
    let result = body(rt, &mut slots);
    // SAFETY: linked above.
    unsafe { rt.th.unlink_roots(&raw mut range) };
    result
}

/// Overwrites the dead native stack below the caller, so stale words left by returned
/// helpers cannot act as conservative roots in the next collection.
#[inline(never)]
#[expect(
    clippy::large_stack_arrays,
    reason = "the buffer must cover the dead frames it overwrites"
)]
pub const fn scrub_stack() {
    let mut buffer = [0_usize; 4096];
    black_box(&mut buffer);
}

/// A full collection after [`scrub_stack`]: objects a test reached only inside returned
/// `#[inline(never)]` helpers are then reclaimed.
#[inline(never)]
pub fn collect(rt: &mut Rt) {
    scrub_stack();
    rt.collect();
}

/// The text of a `str` value, for assertions.
pub fn text(value: Value) -> String {
    Gc::<Str>::downcast(value).map_or_else(|| format!("<not a str: {value:?}>"), |s| s.to_string())
}

/// `copyreg._reduce_ex` of [`Runtime::with_pickle_imports`]: `("copyreg._reduce_ex", protocol)`.
fn stand_in_reduce_ex(rt: &mut Rt, _this: Value, args: &[Value]) -> PyResult<Value> {
    let marker = string::from_str(rt, "copyreg._reduce_ex")?;
    tuple::from_slice(rt, &[marker, args[1]])
}

/// `copyreg._slotnames` of [`Runtime::with_pickle_imports`]: always `[]`.
fn stand_in_slot_names(rt: &mut Rt, _this: Value, _class: Value) -> PyResult<Value> {
    list::from_slice(rt, &[])
}

/// The native body of the stand-in `copyreg._reduce_ex`.
static STAND_IN_REDUCE_EX: MethodDef = MethodDef::method(
    "_reduce_ex",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: stand_in_reduce_ex,
    },
);
/// The native body of the stand-in `copyreg._slotnames`.
static STAND_IN_SLOT_NAMES: MethodDef =
    MethodDef::method("_slotnames", NativeFn::OneArg(stand_in_slot_names));

/// An object with the attributes `entries`, standing in for a module: an instance of a
/// fresh class whose namespace holds them.
fn module_like(rt: &mut Rt, entries: &[(&str, Value)]) -> PyResult<Value> {
    let ns = dict::new(rt)?;
    let map = Gc::<Dict>::downcast(ns).expect("dict::new returns a dict");
    for &(key, value) in entries {
        let key = string::from_str(rt, key)?;
        dict::setitem(rt, map, key, value)?;
    }
    let name = string::from_str(rt, "module_like")?;
    let bases = tuple::from_slice(rt, &[])?;
    let metatype = rt.ty(BuiltinType::Type);
    let class = typeops::call_type(rt, metatype, &[name, bases, ns], Value::NONE)?;
    call(rt, class, &[], Value::NONE)
}

/// The import hook of [`Runtime::with_pickle_imports`].
fn pickle_import_hook(rt: &mut Rt, name: Value) -> PyResult<Value> {
    match text(name).as_str() {
        "copyreg" => {
            let newobj = string::from_str(rt, "copyreg.__newobj__")?;
            let newobj_ex = string::from_str(rt, "copyreg.__newobj_ex__")?;
            let reduce_ex = descr::new_native_function(rt, &STAND_IN_REDUCE_EX, Value::NONE)?;
            let slot_names = descr::new_native_function(rt, &STAND_IN_SLOT_NAMES, Value::NONE)?;
            module_like(
                rt,
                &[
                    ("__newobj__", newobj),
                    ("__newobj_ex__", newobj_ex),
                    ("_reduce_ex", reduce_ex),
                    ("_slotnames", slot_names),
                ],
            )
        }
        "builtins" => {
            let getattr = string::from_str(rt, "builtins.getattr")?;
            module_like(rt, &[("getattr", getattr)])
        }
        other => Err(rt.raise(Exc::ImportError, format!("No module named '{other}'"))),
    }
}
