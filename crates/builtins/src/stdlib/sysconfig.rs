//! The native `_sysconfig` module, as CPython 3.15's `Modules/_sysconfig.c` on POSIX.
//!
//! `config_vars()` reports the build variables the interpreter fixes at compile time:
//! x2 is neither a free-threaded (`Py_GIL_DISABLED`) nor a debug (`Py_DEBUG`) build.

use abi::Value;
use objects::{MethodDef, NativeFn, PyResult, Rt, dict, intern, string};
use vm::VmThread;

/// `_sysconfig.config_vars()`: `{'Py_GIL_DISABLED': 0, 'Py_DEBUG': 0}`.
fn config_vars(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let config = dict::new(rt)?;
    let entries = objects::Gc::<dict::Dict>::downcast(config).expect("new dict");
    for name in ["Py_GIL_DISABLED", "Py_DEBUG"] {
        let key = intern::intern_static(rt, name)?;
        dict::setitem(rt, entries, key, Value::int(0).expect("zero"))?;
    }
    Ok(config)
}

static CONFIG_VARS: MethodDef = MethodDef::method("config_vars", NativeFn::NoArgs(config_vars))
    .with_doc(
        "config_vars($module, /)\n--\n\nReturns a dictionary containing build variables intended to be exposed by sysconfig.",
    );

/// Creates `_sysconfig`, the helper `sysconfig` reads build variables from.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_sysconfig")?;
    let doc = string::from_str(&mut vm.rt, "A helper for the sysconfig module.")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    crate::module::native(&mut vm.rt, module, &CONFIG_VARS)?;
    Ok(module)
}
