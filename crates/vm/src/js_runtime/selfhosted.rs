//! Calls into `internal:es-builtins` (`lib/ts/internal/es-builtins.ts`), the self-hosted
//! ECMAScript algorithms: the generic `Array.prototype` methods for receivers that are not
//! arrays (or whose species is not `Array`), `Object.groupBy` and `Array.fromAsync`. The natives that delegate here run JS, so they carry no `NativeSig`.

use abi::Value;
use compiler::CodeFlags;
use objects::{Gc, MethodDef, PyResult, Rt, attribute, call, descr};
use crate::function::Function;

use super::{library, name, state_rt, vm_of};
use crate::registry::StateKey;

pub(super) mod arrays;

/// The loaded `internal:es-builtins` module.
static MODULE: StateKey = StateKey::new("js.internal.es_builtins");

/// A trusted library body whose loop and callback are ordinary bytecode frames.
/// The native wrapper owns spec validation/setup; the loop owns iteration state,
/// so a side exit cannot replay a callback which has already run.
pub(super) struct CallbackKernel {
    module: &'static str,
    export: &'static str,
    function: StateKey,
}

impl CallbackKernel {
    pub(super) const fn new(module: &'static str, export: &'static str) -> Self {
        Self { module, export, function: StateKey::new(export) }
    }

    pub(super) fn call(&'static self, rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
        let mut function = state_rt(rt, &self.function);
        if function.is_unbound() {
            return abi::rooted(rt, args.len(), |rt, roots| {
                roots.copy_from_slice(0, args);
                let module = library::intrinsic(vm_of(rt), self.module)?;
                let key = name(rt, self.export)?;
                function = attribute::getattr(rt, module, key)?;
                vm_of(rt).set_state(&self.function, function);
                call::call(rt, function, roots, Value::NONE)
            });
        }
        call::call(rt, function, args, Value::NONE)
    }
}

/// When a plain call from library bytecode has exactly the callback's builtin
/// receiver convention. Retain the native path for small scans, profilers, exotic
/// callables and any invocation that actually needs to bind a non-undefined `this`.
pub(super) fn direct_callback(rt: &Rt, callback: Value, this_arg: Value, count: usize) -> bool {
    // SAFETY: js_runtime builtins always receive the active VM runtime.
    let vm = unsafe { crate::VmThread::from_rt_ref(rt) };
    if !this_arg.is_undefined() || !vm.config().jit || count < usize::from(vm.config().jit_hotloop.max(1))
        || vm.tracing_active() || rt.heap().alloc_observed()
    {
        return false;
    }
    let Some(function) = Gc::<Function>::exact(callback) else { return false };
    let code = function.code();
    code.has_flags(CodeFlags::JS | CodeFlags::OPTIMIZED) && !code.is_resumable()
        && (!code.has_flags(CodeFlags::METHOD) || code.has_flags(CodeFlags::JS_THIS))
}

/// A builtin-only leaf, retained by the runtime and passed to the loop as an
/// argument rather than obtained through a mutable JS global or prototype.
pub(super) fn kernel_native(rt: &mut Rt, key: &'static StateKey, def: &'static MethodDef) -> PyResult<Value> {
    let mut callable = state_rt(rt, key);
    if callable.is_unbound() {
        callable = descr::new_native_function(rt, def, Value::NONE)?;
        vm_of(rt).set_state(key, callable);
    }
    Ok(callable)
}

/// Calls the export `export` of `internal:es-builtins` with `args` (a method's receiver
/// first), loading the module on first use.
///
/// # Errors
/// Whatever the algorithm throws; module load failures.
pub(super) fn call(rt: &mut Rt, export: &'static str, args: &[Value]) -> PyResult<Value> {
    let mut module = state_rt(rt, &MODULE);
    if module.is_unbound() {
        module = library::load(vm_of(rt), "internal:es-builtins")?;
        vm_of(rt).set_state(&MODULE, module);
    }
    let key = name(rt, export)?;
    let function = attribute::getattr(rt, module, key)?;
    call::call(rt, function, args, Value::NONE)
}
