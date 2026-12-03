//! Shared closure environments: `MAKE_FUNCTION` with an environment spec.
//!
//! A function whose code makes several closures over bindings that have one instance per
//! activation keeps one tuple per activation, in a fixed frame slot that is unbound until
//! the first such closure is made. Every closure made with an environment spec takes that
//! tuple as its `__closure__` and reads its free variables at the tuple's indices; a
//! creation site stores the entries its child reads that no earlier site is known to have
//! stored (the spec's window and targets). Entries no site has stored yet are JavaScript
//! `undefined`, and no function that reads them exists.

use abi::{FUNC_SLOT, Thread, Value};
use objects::tuple::{self, Tuple};
use objects::{Gc, PyResult};

use crate::code::{Code, ENV_SPEC_TARGETS};
use crate::frame;
use crate::function::{self, FunctionField, frame_function};
use crate::state::VmThread;

/// The decoded head of an environment spec constant.
struct Site {
    /// First window slot.
    base: usize,
    /// The environment's frame slot.
    slot: usize,
    /// The environment's length.
    len: usize,
    /// The spec tuple: the targets follow [`ENV_SPEC_TARGETS`].
    spec: Gc<Tuple>,
}

impl Site {
    /// # Safety
    /// `spec` is a verified environment spec constant.
    #[inline(always)]
    unsafe fn of(spec: Value) -> Self {
        // SAFETY: caller contract: an exact tuple of at least three ints.
        unsafe {
            let spec = Gc::<Tuple>::exact(spec).unwrap_unchecked();
            let items = tuple::as_slice(&spec);
            Self {
                base: crate::code::spec_window_base(*items.get_unchecked(0)),
                slot: items.get_unchecked(1).as_int() as usize,
                len: items.get_unchecked(2).as_int() as usize,
                spec,
            }
        }
    }

    /// Stores the window's entries at their targets.
    ///
    /// # Safety
    /// `base` is the frame the verified spec describes and `env` its environment.
    #[inline(always)]
    unsafe fn store(&self, vm: &VmThread, base: *mut Value, env: Gc<Tuple>) {
        let targets = &tuple::as_slice(&self.spec)[ENV_SPEC_TARGETS..];
        if targets.is_empty() {
            return;
        }
        for (index, target) in targets.iter().enumerate() {
            // SAFETY: the verified window holds one entry per target, each inside the tuple.
            unsafe {
                let value = base.add(self.base + index).read();
                tuple::set_environment_item(env, target.as_int() as usize, value);
            }
        }
        // The tuple may be old by now: one barrier covers every store.
        vm.rt.barrier(env);
    }
}

/// Whether `spec` is an environment spec (an int spec has no environment).
#[inline(always)]
pub fn is_env_spec(spec: Value) -> bool {
    !spec.is_int()
}

/// `MAKE_FUNCTION` with an environment spec, for callers that must not collect: `None`
/// unless the heap grants every object needed. The environment, once made, is in its slot
/// and holds this site's entries either way; nothing else was made.
///
/// # Safety
/// `th` is the running thread and `base` its frame; `code` and `spec` are the instruction's
/// verified constants.
#[inline(always)]
pub unsafe fn try_make_function(th: *mut Thread, base: *mut Value, code: Value, spec: Value) -> Option<Value> {
    // SAFETY: caller contract; nothing below collects or raises.
    unsafe {
        let vm = VmThread::from_thread(th);
        let site = Site::of(spec);
        let slot = base.add(site.slot);
        let env = match Gc::<Tuple>::exact(slot.read()) {
            Some(env) => env,
            None => {
                let env = tuple::try_filled(&mut vm.rt, site.len, Value::UNDEFINED)?;
                slot.write(env.value(&vm.rt));
                env
            }
        };
        site.store(vm, base, env);
        let code = Gc::<Code>::downcast(code)?;
        let parent = frame_function(frame::header(base, FUNC_SLOT));
        let function = function::try_new(vm, code, parent.globals(), parent.builtins())?;
        function::init_field(&vm.rt, function, FunctionField::Closure, env.value(&vm.rt));
        Some(function.value(&vm.rt))
    }
}

/// [`try_make_function`] out of line for a handler body: `MISSING` for `None`.
///
/// # Safety
/// As [`try_make_function`].
#[inline(never)]
pub(crate) unsafe extern "C" fn try_make_function_granted(
    th: *mut Thread,
    base: *mut Value,
    code: Value,
    spec: Value,
) -> Value {
    // SAFETY: caller contract.
    unsafe { try_make_function(th, base, code, spec) }.unwrap_or(Value::MISSING)
}

/// `MAKE_FUNCTION` with an environment spec in the published frame, for a slow path or a
/// machine-code template: the granted objects first, then collecting as needed; `ERR` with
/// the exception pending when an allocation raised. Out of line, so a caller that returns
/// it keeps its other paths' registers.
///
/// # Safety
/// `th` is the running thread with the instruction's frame published; `code` and `spec` are
/// its verified constants.
#[inline(never)]
pub unsafe fn make_function_published(th: *mut Thread, code: Value, spec: Value) -> u64 {
    // SAFETY: caller contract.
    unsafe {
        let base = VmThread::from_thread(th).rt.thread().base;
        if let Some(function) = try_make_function(th, base, code, spec) {
            return function.to_bits();
        }
        objects::to_abi(make_function(th, base, code, spec))
    }
}

/// `MAKE_FUNCTION` with an environment spec, collecting as needed.
///
/// # Safety
/// `th` is the running thread with the frame `base` published; `code` and `spec` are the
/// instruction's verified constants.
pub unsafe fn make_function(th: *mut Thread, base: *mut Value, code: Value, spec: Value) -> PyResult<Value> {
    // SAFETY: caller contract. The published frame roots the environment through its slot
    // and the window; the collector moves nothing.
    unsafe {
        let vm = VmThread::from_thread(th);
        let site = Site::of(spec);
        let slot = base.add(site.slot);
        let env = match Gc::<Tuple>::exact(slot.read()) {
            Some(env) => env,
            None => {
                let env = tuple::filled(&mut vm.rt, site.len, Value::UNDEFINED)?;
                slot.write(env.value(&vm.rt));
                env
            }
        };
        site.store(vm, base, env);
        let code = Gc::<Code>::downcast(code).expect("MAKE_FUNCTION code constant");
        let parent = frame_function(frame::header(base, FUNC_SLOT));
        let function = function::new(vm, code, parent.globals(), parent.builtins())?;
        function::init_field(&vm.rt, function, FunctionField::Closure, env.value(&vm.rt));
        Ok(function.value(&vm.rt))
    }
}
