//! PEP 585/604 expectations probed with CPython 3.14.6.
//! Runtime budget by design: five interpreters, all Match/non-reenter; four normal-GC
//! tests (including the sole stdlib-import program), one small substitution GC-stress
//! test. Each test shares its interpreter across all assertions; no driver matrix.
mod support;
use abi::Value;
use objects::{
    BuiltinType, MethodDef, NativeFn, PyResult, Rt, TypeFlags, attribute, call, compare, container,
    hashing, instance, intern, string, tuple, typeops,
};
use vm::{Driver, VmThread};
fn start_with(config: vm::VmConfig) -> Box<vm::Interpreter> {
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).expect("install");
    interp
}
fn start() -> Box<vm::Interpreter> {
    start_with(support::config(Driver::Match, false, false))
}
fn attr(vm: &mut VmThread, value: Value, name: &'static str) -> Value {
    let key = intern::intern_static(&mut vm.rt, name).expect("name");
    attribute::getattr(&mut vm.rt, value, key).expect("attribute")
}
fn ty(vm: &VmThread, id: BuiltinType) -> Value {
    vm.rt.ty(id).value(&vm.rt)
}
fn repr(vm: &mut VmThread, value: Value) -> String {
    support::repr_of(vm, value)
}
fn run_source(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<generics test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = objects::dict::new(&mut vm.rt).expect("globals");
    let function = vm::function::new(vm, code, globals, vm.builtins()).expect("function");
    vm::call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn native_types_exports_do_not_shadow_python_stdlib() {
    let mut interp = start();
    let vm = interp.main_context_mut();
    run_source(
        vm,
        r#"
import sys
assert 'types' not in sys.modules
assert 'typing' not in sys.modules
import _types
expected = ['AsyncGeneratorType', 'BuiltinFunctionType', 'BuiltinMethodType',
            'CapsuleType', 'CellType', 'ClassMethodDescriptorType', 'CodeType',
            'CoroutineType', 'EllipsisType', 'FrameLocalsProxyType', 'FrameType',
            'FunctionType', 'GeneratorType', 'GenericAlias', 'GetSetDescriptorType',
            'LambdaType', 'LazyImportType', 'MappingProxyType', 'MemberDescriptorType', 'MethodDescriptorType',
            'MethodType', 'MethodWrapperType', 'ModuleType', 'NoneType',
            'NotImplementedType', 'SimpleNamespace', 'TracebackType',
            'UnionType', 'WrapperDescriptorType']
assert sorted(n for n in vars(_types) if not n.startswith('__')) == expected
assert _types.FunctionType is type(lambda: None)
assert _types.LambdaType is _types.FunctionType
assert _types.BuiltinFunctionType is type(len)
assert _types.BuiltinMethodType is _types.BuiltinFunctionType
assert _types.CodeType is type((lambda: None).__code__)
assert _types.ModuleType is type(sys)
assert _types.SimpleNamespace is type(sys.implementation)
assert _types.FrameType is type(sys._getframe())
assert _types.NoneType is type(None)
assert _types.EllipsisType is type(Ellipsis)
assert _types.NotImplementedType is type(NotImplemented)
assert repr(_types.CapsuleType) == "<class 'PyCapsule'>"
try:
    _types.CapsuleType()
except TypeError as error:
    assert str(error) == "cannot create 'PyCapsule' instances"
else:
    assert False
import types
assert types.MappingProxyType is _types.MappingProxyType
assert types.SimpleNamespace is _types.SimpleNamespace
assert types.FunctionType is _types.FunctionType
assert types.GenericAlias is _types.GenericAlias
assert types.new_class('C').__name__ == 'C'
meta, namespace, keywords = types.prepare_class('C')
assert meta is type and namespace == {} and keywords == {}
assert repr(types.GenericAlias(list, (int,))) == 'list[int]'
assert repr(int | str) == 'int | str'
import typing
assert typing.Union is types.UnionType
sys.modules['types'] = None
sys.modules['typing'] = None
assert repr(list[int]) == 'list[int]'
assert repr(int | str) == 'int | str'
"#,
    );
}
#[test]
fn alias_normalization_rendering_and_unpacking() {
    let mut interp = start();
    let vm = interp.main_context_mut();
    let list = ty(vm, BuiltinType::List);
    let int = ty(vm, BuiltinType::Int);
    let alias = builtins::generics::alias(&mut vm.rt, list, int).unwrap();
    assert_eq!(repr(vm, alias), "list[int]");
    assert_eq!(attr(vm, alias, "__origin__"), list);
    let args = attr(vm, alias, "__args__");
    assert_eq!(repr(vm, args), "(<class 'int'>,)");
    let iterator = container::iter(&mut vm.rt, alias).unwrap();
    let unpacked = container::next(&mut vm.rt, iterator).unwrap().unwrap();
    assert_eq!(repr(vm, unpacked), "*list[int]");
    assert_eq!(attr(vm, unpacked, "__unpacked__"), Value::TRUE);
    assert!(!compare::eq(&mut vm.rt, alias, unpacked).unwrap());
    assert_eq!(
        hashing::hash(&mut vm.rt, alias).unwrap(),
        hashing::hash(&mut vm.rt, unpacked).unwrap()
    );
    assert!(container::next(&mut vm.rt, iterator).unwrap().is_none());
    let tuple_type = ty(vm, BuiltinType::Tuple);
    let args = tuple::from_slice(&mut vm.rt, &[int, Value::ELLIPSIS]).unwrap();
    let alias = builtins::generics::alias(&mut vm.rt, tuple_type, args).unwrap();
    assert_eq!(repr(vm, alias), "tuple[int, ...]");
}
#[test]
fn unions_flatten_deduplicate_and_check_instances() {
    let mut interp = start();
    let vm = interp.main_context_mut();
    let int = ty(vm, BuiltinType::Int);
    let str_type = ty(vm, BuiltinType::Str);
    let union = builtins::generics::union(&mut vm.rt, int, str_type).unwrap();
    assert_eq!(repr(vm, union), "int | str");
    let reversed = builtins::generics::union(&mut vm.rt, str_type, int).unwrap();
    assert!(compare::eq(&mut vm.rt, union, reversed).unwrap());
    assert_eq!(
        hashing::hash(&mut vm.rt, union).unwrap(),
        hashing::hash(&mut vm.rt, reversed).unwrap()
    );
    assert!(typeops::isinstance(&mut vm.rt, support::int(1), union).unwrap());
    assert!(typeops::issubclass(&mut vm.rt, int, union).unwrap());
    let namespace =
        objects::Gc::<objects::dict::Dict>::downcast(vm.builtins()).expect("builtins dict");
    for (name, argument) in [("isinstance", support::int(1)), ("issubclass", int)] {
        let key = intern::intern_static(&mut vm.rt, name).unwrap();
        let checker = objects::dict::lookup(&mut vm.rt, namespace, key)
            .unwrap()
            .unwrap();
        assert_eq!(
            call::call(&mut vm.rt, checker, &[argument, union], Value::NONE).unwrap(),
            Value::TRUE
        );
    }
    let nested = builtins::generics::union(&mut vm.rt, union, int).unwrap();
    assert_eq!(repr(vm, nested), "int | str");
    let optional = builtins::generics::union(&mut vm.rt, int, Value::NONE).unwrap();
    assert_eq!(repr(vm, optional), "int | None");
    let list = ty(vm, BuiltinType::List);
    let parameterized = builtins::generics::alias(&mut vm.rt, list, int).unwrap();
    let union = builtins::generics::union(&mut vm.rt, int, parameterized).unwrap();
    assert!(typeops::isinstance(&mut vm.rt, support::int(1), union).unwrap());
    let empty = objects::list::from_slice(&mut vm.rt, &[]).unwrap();
    assert!(typeops::isinstance(&mut vm.rt, empty, union).is_err());
    assert_eq!(
        support::describe_pending(vm),
        "TypeError: isinstance() argument 2 cannot be a parameterized generic"
    );
    let string = string::from_str(&mut vm.rt, "str").unwrap();
    assert_eq!(
        builtins::generics::union(&mut vm.rt, int, string).unwrap(),
        Value::NOT_IMPLEMENTED
    );
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn subst(_: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    Ok(value)
}
fn parameter_repr(rt: &mut Rt, _: Value) -> PyResult<Value> {
    string::from_str(rt, "~T")
}
static PARAMETER_METHODS: &[MethodDef] = &[
    MethodDef::method("__typing_subst__", NativeFn::OneArg(subst)),
    MethodDef::method("__repr__", NativeFn::NoArgs(parameter_repr)),
];
#[test]
fn substitution_uses_protocol_not_concrete_parameter_type() {
    let mut interp = start_with(support::config(Driver::Match, false, true));
    let vm = interp.main_context_mut();
    let custom = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "Parameter",
            module: "test",
            doc: None,
            layout: instance::layout(0),
            flags: TypeFlags::NONE,
            methods: PARAMETER_METHODS,
        },
        &[],
    )
    .unwrap();
    let parameter = instance::new(&mut vm.rt, custom).unwrap();
    let list = ty(vm, BuiltinType::List);
    let int = ty(vm, BuiltinType::Int);
    let alias = builtins::generics::alias(&mut vm.rt, list, parameter).unwrap();
    assert_eq!(repr(vm, alias), "list[~T]");
    let substituted = container::getitem(&mut vm.rt, alias, int).unwrap();
    assert_eq!(repr(vm, substituted), "list[int]");
    let none = tuple::from_slice(&mut vm.rt, &[]).unwrap();
    assert!(container::getitem(&mut vm.rt, alias, none).is_err());
    assert_eq!(
        support::describe_pending(vm),
        // CPython 3.15 (`_Py_subs_parameters`): "at least" only comes from a TypeVar's
        // `__typing_prepare_subst__`, which this parameter type does not define.
        "TypeError: Too few arguments for list[~T]; actual 0, expected 1"
    );
    assert!(container::getitem(&mut vm.rt, substituted, int).is_err());
    assert_eq!(
        support::describe_pending(vm),
        "TypeError: list[int] is not a generic class"
    );
}
#[test]
fn alias_calls_origin_and_class_getitem_is_exactly_installed() {
    let mut interp = start();
    let vm = interp.main_context_mut();
    let list = ty(vm, BuiltinType::List);
    let int = ty(vm, BuiltinType::Int);
    let alias = container::getitem(&mut vm.rt, list, int).unwrap();
    let value = call::call(&mut vm.rt, alias, &[], Value::NONE).unwrap();
    assert_eq!(repr(vm, value), "[]");
    for id in [
        BuiltinType::List,
        BuiltinType::Tuple,
        BuiltinType::Dict,
        BuiltinType::Set,
        BuiltinType::FrozenSet,
        BuiltinType::ClassMethod,
        BuiltinType::StaticMethod,
        BuiltinType::BaseExceptionGroup,
        BuiltinType::ExceptionGroup,
        BuiltinType::Generator,
        BuiltinType::Coroutine,
        BuiltinType::AsyncGenerator,
    ] {
        let value = ty(vm, id);
        let key = intern::intern_static(&mut vm.rt, "__class_getitem__").unwrap();
        assert!(
            attribute::getattr_opt(&mut vm.rt, value, key)
                .unwrap()
                .is_some()
        );
    }
    for key in [
        &vm::template::TEMPLATE_TYPE,
        &vm::template::INTERPOLATION_TYPE,
    ] {
        let value = vm
            .registered_type(key)
            .expect("template type")
            .value(&vm.rt);
        let alias = container::getitem(&mut vm.rt, value, int).unwrap();
        assert_eq!(attr(vm, alias, "__origin__"), value);
    }
    let type_type = ty(vm, BuiltinType::Type);
    let key = intern::intern_static(&mut vm.rt, "__class_getitem__").unwrap();
    assert!(
        attribute::getattr_opt(&mut vm.rt, type_type, key)
            .unwrap()
            .is_none()
    );
}
