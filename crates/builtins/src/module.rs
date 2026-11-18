//! Builtin module construction and namespace insertion.

use abi::Value;
use objects::{BuiltinType, Exc, Gc, MethodDef, PyResult, Rt, descr, dict, intern, string};
use vm::{VmThread, module as pymodule};

/// Inserts a Python value into a module's namespace.
pub fn add(vm: &mut VmThread, module: Value, name: &'static str, value: Value) -> PyResult<()> {
    set(&mut vm.rt, module, name, value)
}

pub(crate) fn set(rt: &mut Rt, module: Value, name: &'static str, value: Value) -> PyResult<()> {
    let namespace = pymodule::namespace(Gc::<pymodule::Module>::downcast(module).expect("module"));
    let key = intern::intern_static(rt, name)?;
    dict::setitem(rt, namespace, key, value)
}

pub(crate) fn name_is(value: Value, expected: &str) -> bool {
    let name = Gc::<objects::string::Str>::downcast(value).expect("keyword name");
    // Latin-1 units equal the expected spelling's bytes exactly when it is ASCII.
    match string::narrow_units(&name) {
        Some(units) if expected.is_ascii() => units == expected.as_bytes(),
        _ => string::code_points(name).eq(expected.chars().map(u32::from)),
    }
}
pub(crate) fn get(rt: &mut Rt, module: Value, name: &'static str) -> PyResult<Option<Value>> {
    let namespace = pymodule::namespace(Gc::<pymodule::Module>::downcast(module).expect("module"));
    let key = intern::intern_static(rt, name)?;
    dict::lookup(rt, namespace, key)
}

pub(crate) fn native(rt: &mut Rt, module: Value, def: &'static MethodDef) -> PyResult<Value> {
    let value = descr::new_native_function(rt, def, module)?;
    set(rt, module, def.name, value)?;
    Ok(value)
}

pub(crate) fn new(vm: &mut VmThread, name: &'static str) -> PyResult<Value> {
    let key = intern::intern_static(&mut vm.rt, name)?;
    let module = pymodule::new(&mut vm.rt, key)?;
    let value = module.value(&vm.rt);
    vm::import::set_builtin_metadata(vm, value)?;
    let modules = Gc::<dict::Dict>::exact(vm.modules()).expect("sys.modules installed");
    dict::setitem(&mut vm.rt, modules, key, value)?;
    Ok(value)
}

pub(crate) fn populate(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for id in [
        BuiltinType::Object,
        BuiltinType::Type,
        BuiltinType::Int,
        BuiltinType::Bool,
        BuiltinType::Float,
        BuiltinType::Complex,
        BuiltinType::Str,
        BuiltinType::Bytes,
        BuiltinType::ByteArray,
        BuiltinType::MemoryView,
        BuiltinType::List,
        BuiltinType::Tuple,
        BuiltinType::Dict,
        BuiltinType::Set,
        BuiltinType::FrozenDict,
        BuiltinType::FrozenSet,
        BuiltinType::Range,
        BuiltinType::Slice,
        BuiltinType::ClassMethod,
        BuiltinType::StaticMethod,
        BuiltinType::Property,
        BuiltinType::Super,
    ] {
        let value = vm.rt.ty(id).value(&vm.rt);
        add(vm, module, id.spec().name, value)?;
    }
    for &exc in Exc::ALL {
        let id = exc.builtin();
        let value = vm.rt.ty(id).value(&vm.rt);
        add(vm, module, id.spec().name, value)?;
    }
    let os_error = vm.rt.ty(BuiltinType::OSError).value(&vm.rt);
    for name in ["EnvironmentError", "IOError"] {
        add(vm, module, name, os_error)?;
    }
    for (name, value) in [
        ("None", Value::NONE),
        ("True", Value::TRUE),
        ("False", Value::FALSE),
        ("Ellipsis", Value::ELLIPSIS),
        ("NotImplemented", Value::NOT_IMPLEMENTED),
        ("__debug__", Value::TRUE),
    ] {
        add(vm, module, name, value)?;
    }
    let doc = string::from_str(
        &mut vm.rt,
        "Built-in functions, types, exceptions, and other objects.\n\nThis module provides direct access to all 'built-in'\nidentifiers of Python; for example, builtins.len is\nthe full name for the built-in function len().\n\nThis module is not normally accessed explicitly by most\napplications, but can be useful in modules that provide\nobjects with the same name as a built-in value, but in\nwhich the built-in of that name is also needed.",
    )?;
    add(vm, module, "__doc__", doc)
}
