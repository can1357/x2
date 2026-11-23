//! Calls into `internal:es-builtins` (`lib/ts/internal/es-builtins.ts`), the self-hosted
//! ECMAScript algorithms: the generic `Array.prototype` methods for receivers that are not
//! arrays (or whose species is not `Array`), `Object.groupBy` and `Array.fromAsync`. The natives that delegate here run JS, so they carry no `NativeSig`.

use abi::Value;
use objects::{PyResult, Rt, attribute, call};

use super::{library, name, state_rt, vm_of};
use crate::registry::StateKey;

/// The loaded `internal:es-builtins` module.
static MODULE: StateKey = StateKey::new("js.internal.es_builtins");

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
