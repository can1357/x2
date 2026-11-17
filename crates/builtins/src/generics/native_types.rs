//! The native backing types imported by Python's real types.py.
use super::*;

fn capsule_new(rt: &mut Rt, _: Value, _: &[Value], _: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::TypeError, "cannot create 'PyCapsule' instances"))
}
static CAPSULE_METHODS: &[MethodDef] = &[MethodDef::new(NativeFn::Keywords(capsule_new))];

pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    let capsule = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "PyCapsule",
            module: "builtins",
            doc: None,
            layout: instance::layout(0),
            flags: TypeFlags::NONE,
            methods: CAPSULE_METHODS,
        },
        &[],
    )?;
    vm.register_type(&CAPSULE, capsule);
    let module = crate::module::new(vm, "_types")?;
    let doc = string::from_str(&mut vm.rt, "Define names for built-in types.")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for (name, id) in [
        ("AsyncGeneratorType", BuiltinType::AsyncGenerator),
        ("BuiltinFunctionType", BuiltinType::BuiltinFunction),
        ("BuiltinMethodType", BuiltinType::BuiltinFunction),
        ("CellType", BuiltinType::Cell),
        (
            "ClassMethodDescriptorType",
            BuiltinType::ClassMethodDescriptor,
        ),
        ("CodeType", BuiltinType::Code),
        ("CoroutineType", BuiltinType::Coroutine),
        ("EllipsisType", BuiltinType::Ellipsis),
        ("FunctionType", BuiltinType::Function),
        ("GeneratorType", BuiltinType::Generator),
        ("GetSetDescriptorType", BuiltinType::GetSetDescriptor),
        ("LambdaType", BuiltinType::Function),
        ("MappingProxyType", BuiltinType::MappingProxy),
        ("MemberDescriptorType", BuiltinType::MemberDescriptor),
        ("MethodDescriptorType", BuiltinType::MethodDescriptor),
        ("MethodType", BuiltinType::Method),
        ("MethodWrapperType", BuiltinType::MethodWrapper),
        ("ModuleType", BuiltinType::Module),
        ("NoneType", BuiltinType::NoneType),
        ("NotImplementedType", BuiltinType::NotImplementedType),
        ("WrapperDescriptorType", BuiltinType::WrapperDescriptor),
    ] {
        let value = vm.rt.ty(id).value(&vm.rt);
        crate::module::add(vm, module, name, value)?;
    }
    for (name, key) in [
        ("CapsuleType", &CAPSULE),
        ("GenericAlias", &GENERIC_ALIAS),
        ("UnionType", &UNION),
        ("SimpleNamespace", &crate::sys::NAMESPACE_TYPE),
        ("LazyImportType", &vm::import::LAZY_IMPORT_TYPE),
        (
            "FrameLocalsProxyType",
            &vm::traceback::FRAME_LOCALS_PROXY_TYPE,
        ),
    ] {
        let ty = registered(vm, key)?;
        let value = ty.value(&vm.rt);
        crate::module::add(vm, module, name, value)?;
    }
    let frame = registered(vm, &vm::traceback::FRAME_TYPE)?.value(&vm.rt);
    crate::module::add(vm, module, "FrameType", frame)?;
    let traceback = registered(vm, &vm::traceback::TRACEBACK_TYPE)?.value(&vm.rt);
    crate::module::add(vm, module, "TracebackType", traceback)
}
