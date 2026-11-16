//! Compiler intrinsics and the native PEP 695 typing objects.

use abi::{FUNC_SLOT, Value};
use compiler::Intrinsic;
use objects::dict::Dict;
use objects::string::Str;
use objects::tuple::Tuple;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, attribute, call,
    container, descr, dict, instance, intern, list, number, repr, string, tuple, typeops,
};
use vm::{TypeKey, VmThread, frame, function};

static TYPEVAR_TYPE: TypeKey = TypeKey::new("typing.TypeVar");
static PARAMSPEC_TYPE: TypeKey = TypeKey::new("typing.ParamSpec");
static TYPEVARTUPLE_TYPE: TypeKey = TypeKey::new("typing.TypeVarTuple");
static ALIAS_TYPE: TypeKey = TypeKey::new("typing.TypeAliasType");
static GENERIC_TYPE: TypeKey = TypeKey::new("typing.Generic");
static UNPACK_TYPE: TypeKey = TypeKey::new("typing._UnpackGenericAlias");
static UNPACK_FORM_TYPE: TypeKey = TypeKey::new("typing._UnpackSpecialForm");
static PARAMSPEC_ARGS_TYPE: TypeKey = TypeKey::new("typing.ParamSpecArgs");
static PARAMSPEC_KWARGS_TYPE: TypeKey = TypeKey::new("typing.ParamSpecKwargs");
static NO_DEFAULT_TYPE: TypeKey = TypeKey::new("typing.NoDefaultType");
static CONST_EVAL_TYPE: TypeKey = TypeKey::new("typing._ConstEvaluator");
use crate::{module, scope, sys};

// All objects use the shared Instance family; every edge lives in barriered fields.
const NAME: usize = 0;
const MODULE: usize = 1;
const BOUND: usize = 2;
const EVAL_BOUND: usize = 3;
const CONSTRAINTS: usize = 4;
const EVAL_CONSTRAINTS: usize = 5;
const DEFAULT: usize = 6;
const EVAL_DEFAULT: usize = 7;
const COVARIANT: usize = 8;
const CONTRAVARIANT: usize = 9;
const INFER: usize = 10;
const PARAMS: usize = 11;
const VALUE: usize = 12;
const EVAL_VALUE: usize = 13;
const ORIGIN: usize = 14;
const ARGS: usize = 15;

static TYPEVAR_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(typevar_new)),
    MethodDef::getter("__name__", name),
    MethodDef::getter("__bound__", bound),
    MethodDef::getter("__constraints__", constraints),
    MethodDef::getter("__default__", default),
    MethodDef::getter("evaluate_bound", evaluate_bound),
    MethodDef::getter("evaluate_constraints", evaluate_constraints),
    MethodDef::getter("evaluate_default", evaluate_default),
    MethodDef::getter("__covariant__", covariant),
    MethodDef::getter("__contravariant__", contravariant),
    MethodDef::getter("__infer_variance__", infer),
    MethodDef::method("has_default", NativeFn::NoArgs(has_default)),
    MethodDef::method("__repr__", NativeFn::NoArgs(param_repr)),
    MethodDef::method("__typing_subst__", NativeFn::OneArg(typevar_subst)),
    MethodDef::method(
        "__typing_prepare_subst__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: typevar_prepare,
        },
    ),
    MethodDef::method("__or__", NativeFn::OneArg(union)),
    MethodDef::method("__ror__", NativeFn::OneArg(reverse_union)),
];
static PARAMSPEC_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(paramspec_new)),
    MethodDef::getter("__name__", name),
    MethodDef::getter("__bound__", bound),
    MethodDef::getter("__default__", default),
    MethodDef::getter("evaluate_default", evaluate_default),
    MethodDef::getter("__covariant__", covariant),
    MethodDef::getter("__contravariant__", contravariant),
    MethodDef::getter("__infer_variance__", infer),
    MethodDef::getter("args", paramspec_args),
    MethodDef::getter("kwargs", paramspec_kwargs),
    MethodDef::method("__typing_subst__", NativeFn::OneArg(paramspec_subst)),
    MethodDef::method(
        "__typing_prepare_subst__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: paramspec_prepare,
        },
    ),
    MethodDef::method("has_default", NativeFn::NoArgs(has_default)),
    MethodDef::method("__repr__", NativeFn::NoArgs(param_repr)),
];
static TUPLE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(typevartuple_new)),
    MethodDef::method("__typing_subst__", NativeFn::OneArg(typevartuple_subst)),
    MethodDef::method(
        "__typing_prepare_subst__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: typevartuple_prepare,
        },
    ),
    MethodDef::getter("__name__", name),
    MethodDef::getter("__default__", default),
    MethodDef::getter("evaluate_default", evaluate_default),
    MethodDef::method("has_default", NativeFn::NoArgs(has_default)),
    MethodDef::method("__repr__", NativeFn::NoArgs(param_repr)),
    MethodDef::method("__iter__", NativeFn::NoArgs(unpack_iter)),
];
static ALIAS_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(typealias_new)),
    MethodDef::getter("__name__", name),
    MethodDef::getter("__module__", module_name),
    MethodDef::getter("__type_params__", params),
    MethodDef::getter("__parameters__", params),
    MethodDef::getter("__value__", value),
    MethodDef::getter("evaluate_value", evaluate_value),
    MethodDef::method("__repr__", NativeFn::NoArgs(name)),
    MethodDef::method("__getitem__", NativeFn::OneArg(alias_subscript)),
    MethodDef::method("__or__", NativeFn::OneArg(union)),
    MethodDef::method("__ror__", NativeFn::OneArg(reverse_union)),
];
static GENERIC_METHODS: &[MethodDef] = &[
    MethodDef::class_method("__class_getitem__", NativeFn::OneArg(generic_subscript)),
    MethodDef::class_method(
        "__init_subclass__",
        NativeFn::Keywords(generic_init_subclass),
    ),
];
static UNPACK_FORM_METHODS: &[MethodDef] = &[
    MethodDef::method("__repr__", NativeFn::NoArgs(unpack_form_repr)),
    MethodDef::method("__getitem__", NativeFn::OneArg(unpack_form_subscript)),
];
static UNPACK_METHODS: &[MethodDef] = &[
    MethodDef::getter("__origin__", unpack_origin),
    MethodDef::getter("__args__", arguments),
    MethodDef::getter("__parameters__", params),
    MethodDef::getter(
        "__typing_is_unpacked_typevartuple__",
        is_unpacked_typevartuple,
    ),
    MethodDef::getter("__typing_unpacked_tuple_args__", unpack_tuple_args),
    MethodDef::method("__getitem__", NativeFn::OneArg(unpack_subscript)),
    MethodDef::method("__repr__", NativeFn::NoArgs(unpack_repr)),
];
static PARAMSPEC_PART_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::OneArg(paramspec_part_new)),
    MethodDef::getter("__origin__", origin),
    MethodDef::method("__repr__", NativeFn::NoArgs(paramspec_part_repr)),
    MethodDef::method("__eq__", NativeFn::OneArg(paramspec_part_eq)),
];
static NO_DEFAULT_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(no_default_new)),
    MethodDef::method("__repr__", NativeFn::NoArgs(no_default_repr)),
];
static CONST_EVAL_METHODS: &[MethodDef] = &[
    MethodDef::method("__call__", NativeFn::Keywords(const_eval)),
    MethodDef::method("__repr__", NativeFn::NoArgs(const_eval_repr)),
];
static PRINT_EXPR: MethodDef = MethodDef::method("_print_expr", NativeFn::OneArg(print_expr));
static TYPE_VAR: MethodDef = MethodDef::method("_typevar", NativeFn::OneArg(typevar));
static TYPE_VAR_BOUND: MethodDef = MethodDef::method(
    "_typevar_with_bound",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: typevar_bound,
    },
);
static TYPE_VAR_CONSTRAINTS: MethodDef = MethodDef::method(
    "_typevar_with_constraints",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: typevar_constraints,
    },
);
static PARAM_SPEC: MethodDef = MethodDef::method("_paramspec", NativeFn::OneArg(paramspec));
static TYPE_VAR_TUPLE: MethodDef =
    MethodDef::method("_typevartuple", NativeFn::OneArg(typevartuple));
static SET_DEFAULT: MethodDef = MethodDef::method(
    "_set_typeparam_default",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: set_default,
    },
);
static SUBSCRIPT_GENERIC: MethodDef =
    MethodDef::method("_subscript_generic", NativeFn::OneArg(subscript_generic));
static TYPE_ALIAS: MethodDef = MethodDef::method(
    "_typealias",
    NativeFn::Positional {
        min: 3,
        max: 3,
        f: typealias,
    },
);
static IDENTITY: MethodDef = MethodDef::method("_idfunc", NativeFn::OneArg(identity));

pub fn install(vm: &mut VmThread) -> PyResult<()> {
    let module = module::new(vm, "_typing")?;
    let doc = string::from_str(
        &mut vm.rt,
        "Primitives and accelerators for the typing module.\n",
    )?;
    module::add(vm, module, "__doc__", doc)?;
    let base = vm.rt.ty(BuiltinType::Object);
    for (name, methods, flags) in [
        ("TypeVar", TYPEVAR_METHODS, TypeFlags::NONE),
        ("ParamSpec", PARAMSPEC_METHODS, TypeFlags::NONE),
        ("TypeVarTuple", TUPLE_METHODS, TypeFlags::NONE),
        ("TypeAliasType", ALIAS_METHODS, TypeFlags::NONE),
        (
            "Generic",
            GENERIC_METHODS,
            TypeFlags::BASE_TYPE.union(TypeFlags::HEAP_TYPE),
        ),
        ("_Unpack", UNPACK_METHODS, TypeFlags::NONE),
        ("_UnpackSpecialForm", UNPACK_FORM_METHODS, TypeFlags::NONE),
        ("ParamSpecArgs", PARAMSPEC_PART_METHODS, TypeFlags::NONE),
        ("ParamSpecKwargs", PARAMSPEC_PART_METHODS, TypeFlags::NONE),
        ("NoDefaultType", NO_DEFAULT_METHODS, TypeFlags::NONE),
        ("_ConstEvaluator", CONST_EVAL_METHODS, TypeFlags::NONE),
    ] {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name: if name == "_ConstEvaluator" {
                    "constevaluator"
                } else {
                    name
                },
                module: if name == "_ConstEvaluator" {
                    "builtins"
                } else {
                    "typing"
                },
                doc: None,
                layout: if name == "Generic" {
                    base.layout()
                } else if matches!(name, "TypeVar" | "ParamSpec" | "TypeVarTuple") {
                    // CPython type parameters have a hidden instance dictionary for __module__
                    // and user attributes, without an exposed __dict__ descriptor.
                    let mut layout = instance::layout(17);
                    layout.dict_field = 16;
                    layout
                } else {
                    instance::layout(16)
                },
                flags,
                methods,
            },
            &[base],
        )?;
        if name == "Generic" {
            // Generic is a mutable heap type with object.__new__, not an opaque native instance type.
            ty.flags.set(ty.flags().without(TypeFlags::IMMUTABLE));
        }
        vm.register_type(type_key(name), ty);
        let value = ty.value(&vm.rt);
        if !name.starts_with('_') && name != "NoDefaultType" {
            module::add(vm, module, name, value)?;
        }
    }
    let no_default_ty = type_named(&mut vm.rt, "NoDefaultType")?;
    let no_default = instance::new(&mut vm.rt, no_default_ty)?;
    let namespace = Gc::<Dict>::exact(no_default_ty.dict.get()).expect("type namespace");
    let key = intern::intern_static(&mut vm.rt, "_singleton")?;
    dict::setitem(&mut vm.rt, namespace, key, no_default)?;
    module::add(vm, module, "NoDefault", no_default)?;
    let unpack_ty = type_named(&mut vm.rt, "_UnpackSpecialForm")?;
    let unpack = instance::new(&mut vm.rt, unpack_ty)?;
    let namespace = Gc::<Dict>::exact(unpack_ty.dict.get()).expect("type namespace");
    dict::setitem(&mut vm.rt, namespace, key, unpack)?;
    let union = vm
        .registered_type(&crate::generics::UNION)
        .ok_or_else(|| vm.rt.raise(Exc::SystemError, "Union is not installed"))?;
    let union = union.value(&vm.rt);
    module::add(vm, module, "Union", union)?;
    for (id, def) in [
        (Intrinsic::PrintExpr, &PRINT_EXPR),
        (Intrinsic::TypeVar, &TYPE_VAR),
        (Intrinsic::TypeVarWithBound, &TYPE_VAR_BOUND),
        (Intrinsic::TypeVarWithConstraints, &TYPE_VAR_CONSTRAINTS),
        (Intrinsic::ParamSpec, &PARAM_SPEC),
        (Intrinsic::TypeVarTuple, &TYPE_VAR_TUPLE),
        (Intrinsic::SetTypeParamDefault, &SET_DEFAULT),
        (Intrinsic::SubscriptGeneric, &SUBSCRIPT_GENERIC),
        (Intrinsic::TypeAlias, &TYPE_ALIAS),
    ] {
        let value = descr::new_native_function(&mut vm.rt, def, module)?;
        vm.set_intrinsic(id, value);
    }
    module::native(&mut vm.rt, module, &IDENTITY)?;
    Ok(())
}
fn typing_global(rt: &mut Rt, name: &'static str) -> PyResult<Option<Value>> {
    // SAFETY: typing native methods run with their enclosing VmThread's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let modules = Gc::<Dict>::exact(vm.modules()).expect("module registry");
    let key = intern::intern_static(&mut vm.rt, "typing")?;
    let Some(typing) = dict::lookup(&mut vm.rt, modules, key)? else {
        return Ok(None);
    };
    let key = intern::intern_static(&mut vm.rt, name)?;
    attribute::getattr_opt(&mut vm.rt, typing, key)
}
fn typing_get(rt: &mut Rt, name: &'static str) -> PyResult<Value> {
    if name == "NoDefault" {
        let ty = type_named(rt, "NoDefaultType")?;
        let key = intern::intern_static(rt, "_singleton")?;
        return dict::getitem(
            rt,
            Gc::<Dict>::exact(ty.dict.get()).expect("type namespace"),
            key,
        );
    }
    let ty = type_named(rt, name)?;
    Ok(ty.value(rt))
}
fn type_key(name: &str) -> &'static TypeKey {
    match name {
        "TypeVar" => &TYPEVAR_TYPE,
        "ParamSpec" => &PARAMSPEC_TYPE,
        "TypeVarTuple" => &TYPEVARTUPLE_TYPE,
        "TypeAliasType" => &ALIAS_TYPE,
        "Generic" => &GENERIC_TYPE,
        "_Unpack" => &UNPACK_TYPE,
        "_UnpackSpecialForm" => &UNPACK_FORM_TYPE,
        "ParamSpecArgs" => &PARAMSPEC_ARGS_TYPE,
        "ParamSpecKwargs" => &PARAMSPEC_KWARGS_TYPE,
        "NoDefaultType" => &NO_DEFAULT_TYPE,
        "_ConstEvaluator" => &CONST_EVAL_TYPE,
        _ => unreachable!("private typing type name"),
    }
}
fn type_named(rt: &mut Rt, name: &'static str) -> PyResult<Gc<Type>> {
    // SAFETY: builtin runtime belongs to a VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    vm.registered_type(type_key(name)).ok_or_else(|| {
        vm.rt
            .raise(Exc::SystemError, "typing type is not installed")
    })
}
fn registered_exact(rt: &mut Rt, value: Value, key: &'static TypeKey) -> bool {
    // SAFETY: builtins are invoked with a VmThread's runtime.
    unsafe { VmThread::from_rt(rt) }.is_registered_exact(value, key)
}
fn get(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("typing fields").get(index)
}
fn set(rt: &Rt, this: Value, index: usize, value: Value) {
    rt.fields(this)
        .expect("typing fields")
        .set(rt, index, value);
}
fn caller_module(rt: &mut Rt) -> PyResult<Value> {
    // SAFETY: runtime has a complete published frame or sentinel.
    let function = unsafe { frame::header(rt.th.base, FUNC_SLOT) };
    if function.to_bits() == 0 {
        return string::from_str(rt, "__main__");
    }
    // SAFETY: non-sentinel frames contain an exact Function.
    let globals = unsafe { function::frame_function(function) }.globals();
    let key = rt.name(objects::Name::DunderName);
    dict::lookup(rt, Gc::<Dict>::exact(globals).expect("globals"), key)
        .map(|v| v.unwrap_or(Value::NONE))
}
#[derive(Clone, Copy)]
enum ModuleOrigin {
    Caller,
    Type,
}

fn new_param(
    rt: &mut Rt,
    ty: Gc<Type>,
    name: Value,
    infer: Value,
    module_origin: ModuleOrigin,
) -> PyResult<Value> {
    if !rt.has_type_flags(name, TypeFlags::STR_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{}() argument 'name' must be str, not {}",
                ty.display_name().to_string().to_lowercase(),
                rt.type_name(name)
            ),
        ));
    }
    let this = instance::new(rt, ty)?;
    let module = match module_origin {
        ModuleOrigin::Caller => caller_module(rt)?,
        ModuleOrigin::Type => Value::UNBOUND,
    };
    let no_default = typing_get(rt, "NoDefault")?;
    let empty = rt.consts.empty_tuple;
    for (index, value) in [
        (NAME, name),
        (MODULE, module),
        (BOUND, Value::NONE),
        (EVAL_BOUND, Value::NONE),
        (CONSTRAINTS, empty),
        (EVAL_CONSTRAINTS, Value::NONE),
        (DEFAULT, no_default),
        (EVAL_DEFAULT, Value::NONE),
        (COVARIANT, Value::FALSE),
        (CONTRAVARIANT, Value::FALSE),
        (INFER, infer),
        (PARAMS, empty),
        (VALUE, Value::UNBOUND),
        (EVAL_VALUE, Value::NONE),
        (ORIGIN, Value::NONE),
        (ARGS, empty),
    ] {
        set(rt, this, index, value);
    }
    if ty.layout().has_dict() && matches!(module_origin, ModuleOrigin::Caller) {
        let dictionary = dict::new(rt)?;
        let namespace = Gc::<Dict>::exact(dictionary).expect("type parameter dictionary");
        let key = rt.name(objects::Name::Module);
        dict::setitem(rt, namespace, key, module)?;
        rt.fields(this).expect("type parameter fields").set(
            rt,
            usize::from(ty.layout().dict_field),
            dictionary,
        );
    }
    Ok(this)
}
fn typevar(rt: &mut Rt, _: Value, name: Value) -> PyResult<Value> {
    let ty = type_named(rt, "TypeVar")?;
    new_param(rt, ty, name, Value::TRUE, ModuleOrigin::Type)
}
fn paramspec(rt: &mut Rt, _: Value, name: Value) -> PyResult<Value> {
    let ty = type_named(rt, "ParamSpec")?;
    new_param(rt, ty, name, Value::TRUE, ModuleOrigin::Type)
}
fn typevartuple(rt: &mut Rt, _: Value, name: Value) -> PyResult<Value> {
    let ty = type_named(rt, "TypeVarTuple")?;
    new_param(rt, ty, name, Value::TRUE, ModuleOrigin::Type)
}
fn typevar_bound(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let param = typevar(rt, Value::NONE, args[0])?;
    set(rt, param, BOUND, Value::UNBOUND);
    set(rt, param, EVAL_BOUND, args[1]);
    Ok(param)
}
fn typevar_constraints(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let param = typevar(rt, Value::NONE, args[0])?;
    set(rt, param, CONSTRAINTS, Value::UNBOUND);
    set(rt, param, EVAL_CONSTRAINTS, args[1]);
    Ok(param)
}
fn set_default(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    set(rt, args[0], DEFAULT, Value::UNBOUND);
    set(rt, args[0], EVAL_DEFAULT, args[1]);
    Ok(args[0])
}
fn name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(get(rt, this, NAME))
}
fn module_name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(get(rt, this, MODULE))
}
fn params(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(get(rt, this, PARAMS))
}
fn origin(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(get(rt, this, ORIGIN))
}
fn arguments(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(get(rt, this, ARGS))
}
fn covariant(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(get(rt, this, COVARIANT))
}
fn contravariant(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(get(rt, this, CONTRAVARIANT))
}
fn infer(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(get(rt, this, INFER))
}
fn lazy(rt: &mut Rt, this: Value, cache: usize, evaluator: usize) -> PyResult<Value> {
    let value = get(rt, this, cache);
    if !value.is_unbound() {
        return Ok(value);
    }
    let evaluate = get(rt, this, evaluator);
    let value = call::call(rt, evaluate, &[], Value::NONE)?;
    set(rt, this, cache, value);
    Ok(value)
}
fn bound(rt: &mut Rt, this: Value) -> PyResult<Value> {
    lazy(rt, this, BOUND, EVAL_BOUND)
}
fn constraints(rt: &mut Rt, this: Value) -> PyResult<Value> {
    lazy(rt, this, CONSTRAINTS, EVAL_CONSTRAINTS)
}
fn default(rt: &mut Rt, this: Value) -> PyResult<Value> {
    lazy(rt, this, DEFAULT, EVAL_DEFAULT)
}
fn value(rt: &mut Rt, this: Value) -> PyResult<Value> {
    lazy(rt, this, VALUE, EVAL_VALUE)
}
fn evaluator(rt: &mut Rt, this: Value, cache: usize, evaluator: usize) -> PyResult<Value> {
    let evaluate = get(rt, this, evaluator);
    if !evaluate.is_none() {
        return Ok(evaluate);
    }
    let ty = type_named(rt, "_ConstEvaluator")?;
    let object = instance::new(rt, ty)?;
    let value = get(rt, this, cache);
    set(rt, object, VALUE, value);
    Ok(object)
}
fn evaluate_bound(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if get(rt, this, EVAL_BOUND).is_none() && get(rt, this, BOUND).is_none() {
        Ok(Value::NONE)
    } else {
        evaluator(rt, this, BOUND, EVAL_BOUND)
    }
}
fn evaluate_constraints(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if get(rt, this, EVAL_CONSTRAINTS).is_none()
        && get(rt, this, CONSTRAINTS) == rt.consts.empty_tuple
    {
        Ok(Value::NONE)
    } else {
        evaluator(rt, this, CONSTRAINTS, EVAL_CONSTRAINTS)
    }
}
fn evaluate_default(rt: &mut Rt, this: Value) -> PyResult<Value> {
    evaluator(rt, this, DEFAULT, EVAL_DEFAULT)
}
fn evaluate_value(rt: &mut Rt, this: Value) -> PyResult<Value> {
    evaluator(rt, this, VALUE, EVAL_VALUE)
}
fn const_eval(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if Gc::<Tuple>::downcast(names).is_some_and(|v| tuple::len(v) != 0) {
        return Err(rt.raise(
            Exc::TypeError,
            "constevaluator.__call__() takes no keyword arguments",
        ));
    }
    if args.len() != 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "constevaluator.__call__() takes exactly 1 argument ({} given)",
                args.len()
            ),
        ));
    }
    let format = number::index(rt, args[0])?;
    let format = objects::int::to_i64(format)
        .filter(|v| i32::try_from(*v).is_ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })?;
    let value = get(rt, this, VALUE);
    if format == 4 {
        constant_string(rt, value)
    } else {
        Ok(value)
    }
}
fn constant_string(rt: &mut Rt, value: Value) -> PyResult<Value> {
    rt.check_native_stack(" while formatting a type")?;
    if let Some(ty) = Gc::<Type>::downcast(value) {
        if ty == rt.ty(BuiltinType::NoneType) {
            return string::from_str(rt, "None");
        }
        let name = Gc::<Str>::downcast(ty.qualname.get())
            .expect("type name")
            .to_string();
        let key = rt.name(objects::Name::Module);
        let module = attribute::getattr_opt(rt, value, key)?.and_then(Gc::<Str>::downcast);
        return match module {
            Some(module) if module.to_string() != "builtins" => {
                string::from_str(rt, &format!("{}.{name}", *module))
            }
            _ => string::from_str(rt, &name),
        };
    }
    if let Some(tuple) = Gc::<Tuple>::downcast(value) {
        let mut text = String::from("(");
        for index in 0..tuple::len(tuple) {
            if index != 0 {
                text.push_str(", ");
            }
            let item = constant_string(rt, tuple::item(tuple, index))?;
            text.push_str(&Gc::<Str>::downcast(item).expect("string").to_string());
        }
        if tuple::len(tuple) == 1 {
            text.push(',');
        }
        text.push(')');
        return string::from_str(rt, &text);
    }
    repr::repr(rt, value)
}
fn const_eval_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = get(rt, this, VALUE);
    let text = repr::repr(rt, value)?;
    string::from_str(
        rt,
        &format!(
            "<constevaluator {}>",
            *Gc::<Str>::downcast(text).expect("repr str")
        ),
    )
}
fn has_default(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let no_default = typing_get(rt, "NoDefault")?;
    Ok(Value::from_bool(
        !get(rt, this, EVAL_DEFAULT).is_none() || get(rt, this, DEFAULT) != no_default,
    ))
}
fn param_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = Gc::<Str>::downcast(get(rt, this, NAME))
        .expect("parameter name")
        .to_string();
    let prefix =
        if registered_exact(rt, this, &TYPEVARTUPLE_TYPE) || get(rt, this, INFER) == Value::TRUE {
            ""
        } else if get(rt, this, COVARIANT) == Value::TRUE {
            "+"
        } else if get(rt, this, CONTRAVARIANT) == Value::TRUE {
            "-"
        } else {
            "~"
        };
    string::from_str(rt, &format!("{prefix}{name}"))
}
fn no_default_repr(rt: &mut Rt, _: Value) -> PyResult<Value> {
    string::from_str(rt, "typing.NoDefault")
}
fn no_default_new(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if !args.is_empty() || Gc::<Tuple>::downcast(names).is_some_and(|v| tuple::len(v) != 0) {
        return Err(rt.raise(Exc::TypeError, "NoDefaultType takes no arguments"));
    }
    typing_get(rt, "NoDefault")
}
const fn identity(_: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    Ok(value)
}
fn typevar_new(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    param_new(rt, this, args, names, Parameter::TypeVar)
}
fn paramspec_new(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    param_new(rt, this, args, names, Parameter::ParamSpec)
}
fn typevartuple_new(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    param_new(rt, this, args, names, Parameter::Tuple)
}
#[derive(Clone, Copy)]
enum Parameter {
    TypeVar,
    ParamSpec,
    Tuple,
}
fn param_new(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
    kind: Parameter,
) -> PyResult<Value> {
    let kw = Gc::<Tuple>::downcast(names);
    let count = kw.map_or(0, tuple::len);
    let positional = args.len() - count;
    let label = match kind {
        Parameter::TypeVar => "TypeVar",
        Parameter::ParamSpec => "ParamSpec",
        Parameter::Tuple => "TypeVarTuple",
    };
    let mut parameter_name = if positional == 0 {
        Value::UNBOUND
    } else {
        args[0]
    };
    if !matches!(kind, Parameter::TypeVar) && positional > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{label}() takes at most 1 positional argument ({positional} given)"),
        ));
    }
    let mut bound = Value::NONE;
    let mut default = Value::UNBOUND;
    let mut covariant = Value::FALSE;
    let mut contravariant = Value::FALSE;
    let mut infer = Value::FALSE;
    for i in 0..count {
        let name = Gc::<Str>::downcast(tuple::item(kw.expect("keywords"), i))
            .expect("keyword")
            .to_string();
        let value = args[positional + i];
        match name.as_str() {
            "name" => {
                if !parameter_name.is_unbound() {
                    return Err(rt.raise(
                        Exc::TypeError,
                        format!("argument for {label}() given by name ('name') and position (1)"),
                    ));
                }
                parameter_name = value;
            }
            "bound" if !matches!(kind, Parameter::Tuple) => bound = value,
            "default" => default = value,
            "covariant" if !matches!(kind, Parameter::Tuple) => {
                covariant = Value::from_bool(number::truthy(rt, value)?);
            }
            "contravariant" if !matches!(kind, Parameter::Tuple) => {
                contravariant = Value::from_bool(number::truthy(rt, value)?);
            }
            "infer_variance" if !matches!(kind, Parameter::Tuple) => {
                infer = Value::from_bool(number::truthy(rt, value)?);
            }
            _ => {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("'{name}' is an invalid keyword argument for {label}()"),
                ));
            }
        }
    }
    if parameter_name.is_unbound() {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{label}() missing required argument 'name' (pos 1)"),
        ));
    }
    if covariant == Value::TRUE && contravariant == Value::TRUE {
        return Err(rt.raise(Exc::ValueError, "Bivariant types are not supported."));
    }
    if infer == Value::TRUE && (covariant == Value::TRUE || contravariant == Value::TRUE) {
        return Err(rt.raise(
            Exc::ValueError,
            "Variance cannot be specified with infer_variance.",
        ));
    }
    if positional == 2 && matches!(kind, Parameter::TypeVar) {
        return Err(rt.raise(Exc::TypeError, "A single constraint is not allowed"));
    }
    if positional > 1 && !bound.is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            "Constraints cannot be combined with bound=...",
        ));
    }
    let ty = Gc::<Type>::downcast(this).expect("constructor type");
    let result = new_param(rt, ty, parameter_name, infer, ModuleOrigin::Caller)?;
    if matches!(kind, Parameter::ParamSpec) && bound.is_none() {
        bound = rt.ty(BuiltinType::NoneType).value(rt);
    }
    if Gc::<Str>::downcast(bound).is_some() {
        bound = forward_ref(rt, bound)?;
    }
    set(rt, result, BOUND, bound);
    set(rt, result, COVARIANT, covariant);
    set(rt, result, CONTRAVARIANT, contravariant);
    if positional > 1 {
        let constraints = tuple::from_slice(rt, &args[1..positional])?;
        set(rt, result, CONSTRAINTS, constraints);
    }
    if !default.is_unbound() {
        set(rt, result, DEFAULT, default);
    }
    Ok(result)
}
fn typealias(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let ty = type_named(rt, "TypeAliasType")?;
    let result = new_param(rt, ty, args[0], Value::FALSE, ModuleOrigin::Caller)?;
    let params = if args[1].is_none() {
        rt.consts.empty_tuple
    } else {
        args[1]
    };
    set(rt, result, PARAMS, params);
    set(rt, result, EVAL_VALUE, args[2]);
    Ok(result)
}
fn typealias_new(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [name, value, params] = scope::bind(
        rt,
        "TypeAliasType",
        args,
        names,
        ["name", "value", "type_params"],
        2,
    )?;
    let ty = Gc::<Type>::downcast(this).expect("type");
    let result = new_param(rt, ty, name, Value::FALSE, ModuleOrigin::Caller)?;
    let params = if params.is_unbound() {
        rt.consts.empty_tuple
    } else {
        params
    };
    if Gc::<Tuple>::exact(params).is_none() {
        return Err(rt.raise(Exc::TypeError, "type_params must be a tuple"));
    }
    let type_params = Gc::<Tuple>::exact(params).expect("type parameters");
    for index in 0..tuple::len(type_params) {
        let param = tuple::item(type_params, index);
        if !registered_exact(rt, param, &TYPEVAR_TYPE)
            && !registered_exact(rt, param, &PARAMSPEC_TYPE)
            && !registered_exact(rt, param, &TYPEVARTUPLE_TYPE)
        {
            let text = repr::repr(rt, param)?;
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "Expected a type param, got {}",
                    *Gc::<Str>::downcast(text).expect("repr")
                ),
            ));
        }
    }
    set(rt, result, PARAMS, params);
    set(rt, result, VALUE, value);
    Ok(result)
}
fn print_expr(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let hook = sys::get(rt, "displayhook")?
        .ok_or_else(|| rt.raise(Exc::RuntimeError, "lost sys.displayhook"))?;
    call::call(rt, hook, &[value], Value::NONE)
}
fn paramspec_part(rt: &mut Rt, this: Value, name: &'static str) -> PyResult<Value> {
    let ty = type_named(rt, name)?;
    let part = instance::new(rt, ty)?;
    set(rt, part, ORIGIN, this);
    Ok(part)
}
fn paramspec_args(rt: &mut Rt, this: Value) -> PyResult<Value> {
    paramspec_part(rt, this, "ParamSpecArgs")
}
fn paramspec_kwargs(rt: &mut Rt, this: Value) -> PyResult<Value> {
    paramspec_part(rt, this, "ParamSpecKwargs")
}
fn paramspec_part_new(rt: &mut Rt, this: Value, origin: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(this).expect("component type");
    let part = instance::new(rt, ty)?;
    set(rt, part, ORIGIN, origin);
    Ok(part)
}
fn paramspec_part_eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    if rt.type_of(this) != rt.type_of(other) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let left = get(rt, this, ORIGIN);
    let right = get(rt, other, ORIGIN);
    objects::compare::rich_compare(rt, left, right, objects::RichOp::Eq)
}
fn paramspec_part_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let origin = get(rt, this, ORIGIN);
    let name = if registered_exact(rt, origin, &PARAMSPEC_TYPE) {
        Gc::<Str>::downcast(get(rt, origin, NAME))
            .expect("name")
            .to_string()
    } else {
        let text = repr::to_str(rt, origin)?;
        Gc::<Str>::downcast(text).expect("str").to_string()
    };
    let suffix = if registered_exact(rt, this, &PARAMSPEC_ARGS_TYPE) {
        "args"
    } else {
        "kwargs"
    };
    string::from_str(rt, &format!("{name}.{suffix}"))
}
fn subscript_generic(rt: &mut Rt, _: Value, params: Value) -> PyResult<Value> {
    let params = Gc::<Tuple>::exact(params).expect("intrinsic type parameters");
    let values = list::from_slice(rt, &[])?;
    let output = Gc::<list::List>::exact(values).expect("list");
    for index in 0..tuple::len(params) {
        let param = tuple::item(params, index);
        let param = if registered_exact(rt, param, &TYPEVARTUPLE_TYPE) {
            unpack_marker(rt, param)?
        } else {
            param
        };
        list::append(rt, output, param)?;
    }
    let tuple_type = rt.ty(BuiltinType::Tuple).value(rt);
    let params = call::call(rt, tuple_type, &[values], Value::NONE)?;
    let generic = typing_get(rt, "Generic")?;
    generic_subscript(rt, generic, params)
}
fn generic_subscript(rt: &mut Rt, this: Value, params: Value) -> PyResult<Value> {
    let params = as_tuple(rt, params)?;
    let generic = typing_get(rt, "Generic")?;
    if this != generic {
        return specialize_class(rt, this, params);
    }
    let tuple = Gc::<Tuple>::exact(params).expect("tuple");
    if tuple::len(tuple) == 0 {
        return Err(rt.raise(
            Exc::TypeError,
            "Parameter list to Generic[...] cannot be empty",
        ));
    }
    for i in 0..tuple::len(tuple) {
        let value = tuple::item(tuple, i);
        let unpack_key = intern::intern_static(rt, "__typing_is_unpacked_typevartuple__")?;
        let unpacked = attribute::getattr_opt(rt, value, unpack_key)? == Some(Value::TRUE);
        if !registered_exact(rt, value, &TYPEVAR_TYPE)
            && !registered_exact(rt, value, &PARAMSPEC_TYPE)
            && !unpacked
        {
            return Err(rt.raise(Exc::TypeError,"Parameters to Generic[...] must all be type variables or parameter specification variables."));
        }
        if (0..i).any(|j| tuple::item(tuple, j) == value) {
            return Err(rt.raise(
                Exc::TypeError,
                "Parameters to Generic[...] must all be unique",
            ));
        }
    }
    make_alias(rt, this, params)
}
fn as_tuple(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if Gc::<Tuple>::exact(value).is_some() {
        Ok(value)
    } else {
        tuple::from_slice(rt, &[value])
    }
}
fn collect_parameters(rt: &mut Rt, args: Value) -> PyResult<Value> {
    let result = list::from_slice(rt, &[])?;
    let list = Gc::<list::List>::exact(result).expect("list");
    let args = Gc::<Tuple>::exact(args).expect("tuple");
    for i in 0..tuple::len(args) {
        let arg = tuple::item(args, i);
        let values = if registered_exact(rt, arg, &TYPEVAR_TYPE)
            || registered_exact(rt, arg, &PARAMSPEC_TYPE)
            || registered_exact(rt, arg, &TYPEVARTUPLE_TYPE)
        {
            tuple::from_slice(rt, &[arg])?
        } else {
            let key = intern::intern_static(rt, "__parameters__")?;
            attribute::getattr_opt(rt, arg, key)?.unwrap_or(rt.consts.empty_tuple)
        };
        if let Some(values) = Gc::<Tuple>::exact(values) {
            for j in 0..tuple::len(values) {
                let param = tuple::item(values, j);
                if !container::contains(rt, result, param)? {
                    list::append(rt, list, param)?;
                }
            }
        }
    }
    let tuple_type = rt.ty(BuiltinType::Tuple).value(rt);
    call::call(rt, tuple_type, &[result], Value::NONE)
}
fn make_alias(rt: &mut Rt, origin: Value, args: Value) -> PyResult<Value> {
    crate::generics::alias(rt, origin, args)
}
fn alias_subscript(rt: &mut Rt, this: Value, args: Value) -> PyResult<Value> {
    let params = Gc::<Tuple>::exact(get(rt, this, PARAMS)).expect("type parameters");
    if tuple::len(params) == 0 {
        return Err(rt.raise(
            Exc::TypeError,
            "Only generic type aliases are subscriptable",
        ));
    }
    make_alias(rt, this, args)
}
fn unpack_marker(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = type_named(rt, "_Unpack")?;
    let unpack = instance::new(rt, ty)?;
    let args = tuple::from_slice(rt, &[this])?;
    let params = if registered_exact(rt, this, &TYPEVARTUPLE_TYPE) {
        args
    } else {
        let key = intern::intern_static(rt, "__parameters__")?;
        attribute::getattr_opt(rt, this, key)?.unwrap_or(rt.consts.empty_tuple)
    };
    set(rt, unpack, ORIGIN, this);
    set(rt, unpack, ARGS, args);
    set(rt, unpack, PARAMS, params);
    Ok(unpack)
}
fn unpack_iter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let unpack = unpack_marker(rt, this)?;
    let values = tuple::from_slice(rt, &[unpack])?;
    container::iter(rt, values)
}
fn unpack_origin(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let ty = type_named(rt, "_UnpackSpecialForm")?;
    let key = intern::intern_static(rt, "_singleton")?;
    dict::getitem(
        rt,
        Gc::<Dict>::exact(ty.dict.get()).expect("type namespace"),
        key,
    )
}
fn unpack_form_repr(rt: &mut Rt, _: Value) -> PyResult<Value> {
    string::from_str(rt, "typing.Unpack")
}
fn unpack_form_subscript(rt: &mut Rt, _: Value, arg: Value) -> PyResult<Value> {
    let arg = if let Some(args) = Gc::<Tuple>::exact(arg) {
        if tuple::len(args) != 1 {
            return Err(rt.raise(Exc::TypeError, "Unpack accepts only single type."));
        }
        tuple::item(args, 0)
    } else {
        arg
    };
    unpack_marker(rt, arg)
}
fn is_unpacked_typevartuple(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let param = get(rt, this, ORIGIN);
    Ok(Value::from_bool(registered_exact(
        rt,
        param,
        &TYPEVARTUPLE_TYPE,
    )))
}
fn unpack_tuple_args(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let param = get(rt, this, ORIGIN);
    let key = intern::intern_static(rt, "__origin__")?;
    if attribute::getattr_opt(rt, param, key)? != Some(rt.ty(BuiltinType::Tuple).value(rt)) {
        return Ok(Value::NONE);
    }
    let key = intern::intern_static(rt, "__args__")?;
    attribute::getattr(rt, param, key)
}
fn unpack_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let param = get(rt, this, ORIGIN);
    let text = repr::to_str(rt, param)?;
    string::from_str(
        rt,
        &format!(
            "typing.Unpack[{}]",
            *Gc::<Str>::downcast(text).expect("str")
        ),
    )
}
fn generic_init_subclass(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let generic = typing_get(rt, "Generic")?;
    let class = Gc::<Type>::downcast(this).expect("Generic subclass");
    let namespace = Gc::<Dict>::exact(class.dict.get()).expect("type namespace");
    let base_key = intern::intern_static(rt, "__orig_bases__")?;
    let original_bases = dict::lookup(rt, namespace, base_key)?;
    let bases = original_bases.unwrap_or_else(|| class.bases.get());
    if container::contains(rt, bases, generic)? {
        let name_key = rt.name(objects::Name::DunderName);
        let name = attribute::getattr(rt, this, name_key)?;
        let protocol = module::name_is(name, "Protocol");
        let typed_dict_meta = typing_global(rt, "_TypedDictMeta")?;
        let typed_dict = typed_dict_meta == Some(class.ty().value(rt));
        if original_bases.is_some() || (!protocol && !typed_dict) {
            return Err(rt.raise(Exc::TypeError, "Cannot inherit from plain Generic"));
        }
    }
    let count = Gc::<Tuple>::downcast(names).map_or(0, tuple::len);
    if !args.is_empty() || count != 0 {
        let name = Gc::<Str>::downcast(class.name.get()).expect("class name");
        return Err(rt.raise(
            Exc::TypeError,
            format!("{}.__init_subclass__() takes no keyword arguments", *name),
        ));
    }
    let mut params = if let Some(bases) = original_bases {
        collect_parameters(rt, bases)?
    } else {
        rt.consts.empty_tuple
    };
    if let Some(bases) = original_bases.and_then(Gc::<Tuple>::exact) {
        let mut declared = None;
        for index in 0..tuple::len(bases) {
            let base = tuple::item(bases, index);
            let key = intern::intern_static(rt, "__origin__")?;
            if attribute::getattr_opt(rt, base, key)? == Some(generic) {
                if declared.is_some() {
                    return Err(rt.raise(
                        Exc::TypeError,
                        "Cannot inherit from Generic[...] multiple times.",
                    ));
                }
                declared = Some(alias_parameters(rt, base)?);
            }
        }
        if let Some(declared) = declared {
            let all = Gc::<Tuple>::exact(params).expect("parameters");
            for index in 0..tuple::len(all) {
                let param = tuple::item(all, index);
                if !(0..tuple::len(declared)).any(|i| tuple::item(declared, i) == param) {
                    let text = repr::repr(rt, param)?;
                    return Err(rt.raise(
                        Exc::TypeError,
                        format!(
                            "Some type variables ({}) are not listed in Generic[...]",
                            *Gc::<Str>::downcast(text).expect("repr")
                        ),
                    ));
                }
            }
            params = declared.value(rt);
        }
    }
    let key = intern::intern_static(rt, "__parameters__")?;
    attribute::setattr(rt, this, key, params)?;
    Ok(Value::NONE)
}
fn union(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    crate::generics::union(rt, this, other)
}
fn reverse_union(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    crate::generics::union(rt, other, this)
}

fn forward_ref(rt: &mut Rt, arg: Value) -> PyResult<Value> {
    // SAFETY: builtin runtime belongs to VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm
        .registered_type(&crate::generics::FORWARD_REF)
        .ok_or_else(|| vm.rt.raise(Exc::SystemError, "ForwardRef is not installed"))?;
    let callable = ty.value(&vm.rt);
    call::call(&mut vm.rt, callable, &[arg], Value::NONE)
}
fn typevar_subst(rt: &mut Rt, _: Value, arg: Value) -> PyResult<Value> {
    if arg.is_none() {
        return Ok(rt.ty(BuiltinType::NoneType).value(rt));
    }
    if Gc::<Str>::downcast(arg).is_some() {
        return forward_ref(rt, arg);
    }
    if Gc::<Tuple>::downcast(arg).is_some() {
        let text = repr::repr(rt, arg)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "Parameters to generic types must be types. Got {}.",
                *Gc::<Str>::downcast(text).expect("repr")
            ),
        ));
    }
    let key = intern::intern_static(rt, "__typing_is_unpacked_typevartuple__")?;
    let unpacked = attribute::getattr_opt(rt, arg, key)? == Some(Value::TRUE);
    let key = intern::intern_static(rt, "__unpacked__")?;
    if unpacked || attribute::getattr_opt(rt, arg, key)? == Some(Value::TRUE) {
        let text = repr::to_str(rt, arg)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{} is not valid as type argument",
                *Gc::<Str>::downcast(text).expect("str")
            ),
        ));
    }
    Ok(arg)
}
fn is_param_expr(rt: &mut Rt, arg: Value) -> bool {
    arg == Value::ELLIPSIS
        || Gc::<Tuple>::downcast(arg).is_some()
        || Gc::<list::List>::downcast(arg).is_some()
        || registered_exact(rt, arg, &PARAMSPEC_TYPE)
}
fn paramspec_subst(rt: &mut Rt, _: Value, arg: Value) -> PyResult<Value> {
    if Gc::<list::List>::downcast(arg).is_some() || Gc::<Tuple>::downcast(arg).is_some() {
        let iterable = container::iter(rt, arg)?;
        let items = list::from_slice(rt, &[])?;
        let values = Gc::<list::List>::exact(items).expect("list");
        while let Some(value) = container::next(rt, iterable)? {
            let value = typevar_subst(rt, Value::NONE, value)?;
            list::append(rt, values, value)?;
        }
        let tuple_type = rt.ty(BuiltinType::Tuple).value(rt);
        return call::call(rt, tuple_type, &[items], Value::NONE);
    }
    if !is_param_expr(rt, arg) {
        let text = repr::to_str(rt, arg)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "Expected a list of types, an ellipsis, ParamSpec, or Concatenate. Got {}",
                *Gc::<Str>::downcast(text).expect("str")
            ),
        ));
    }
    Ok(arg)
}
fn typevartuple_subst(rt: &mut Rt, _: Value, _: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::TypeError,
        "Substitution of bare TypeVarTuple is not supported",
    ))
}
fn alias_parameters(rt: &mut Rt, alias: Value) -> PyResult<Gc<Tuple>> {
    let key = intern::intern_static(rt, "__parameters__")?;
    let params = attribute::getattr(rt, alias, key)?;
    Gc::<Tuple>::exact(params)
        .ok_or_else(|| rt.raise(Exc::TypeError, "__parameters__ must be a tuple"))
}
fn parameter_index(rt: &mut Rt, this: Value, alias: Value) -> PyResult<(Gc<Tuple>, usize)> {
    let params = alias_parameters(rt, alias)?;
    let index = (0..tuple::len(params))
        .find(|&i| tuple::item(params, i) == this)
        .ok_or_else(|| rt.raise(Exc::ValueError, "tuple.index(x): x not in tuple"))?;
    Ok((params, index))
}
fn typevar_prepare(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (_, index) = parameter_index(rt, this, args[0])?;
    let values = Gc::<Tuple>::exact(args[1]).expect("prepare arguments tuple");
    let len = tuple::len(values);
    if index == len && has_default(rt, this)? == Value::TRUE {
        let default = default(rt, this)?;
        let tail = tuple::from_slice(rt, &[default])?;
        return tuple::concat(rt, values, Gc::<Tuple>::exact(tail).expect("tuple"));
    }
    if index >= len {
        let alias = repr::to_str(rt, args[0])?;
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "Too few arguments for {}; actual {len}, expected at least {}",
                *Gc::<Str>::downcast(alias).expect("str"),
                index + 1
            ),
        ));
    }
    Ok(args[1])
}
fn paramspec_prepare(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (params, index) = parameter_index(rt, this, args[0])?;
    let values = Gc::<Tuple>::exact(args[1]).expect("prepare arguments tuple");
    let values_value = if index == tuple::len(values) && has_default(rt, this)? == Value::TRUE {
        let default = default(rt, this)?;
        let tail = tuple::from_slice(rt, &[default])?;
        tuple::concat(rt, values, Gc::<Tuple>::exact(tail).expect("tuple"))?
    } else {
        args[1]
    };
    let values = Gc::<Tuple>::exact(values_value).expect("tuple");
    if index >= tuple::len(values) {
        let alias = repr::to_str(rt, args[0])?;
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "Too few arguments for {}",
                *Gc::<Str>::downcast(alias).expect("str")
            ),
        ));
    }
    if tuple::len(params) == 1 && !is_param_expr(rt, tuple::item(values, 0)) {
        return tuple::from_slice(rt, &[values_value]);
    }
    let arg = tuple::item(values, index);
    if Gc::<list::List>::downcast(arg).is_some() {
        let tuple_type = rt.ty(BuiltinType::Tuple).value(rt);
        let replacement = call::call(rt, tuple_type, &[arg], Value::NONE)?;
        let result = list::from_slice(rt, &[])?;
        let result_list = Gc::<list::List>::exact(result).expect("list");
        for i in 0..tuple::len(values) {
            list::append(
                rt,
                result_list,
                if i == index {
                    replacement
                } else {
                    tuple::item(values, i)
                },
            )?;
        }
        return call::call(rt, tuple_type, &[result], Value::NONE);
    }
    Ok(values_value)
}
fn typevartuple_prepare(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (params, index) = parameter_index(rt, this, args[0])?;
    let values = Gc::<Tuple>::exact(args[1]).expect("prepare arguments tuple");
    let alen = tuple::len(values);
    let plen = tuple::len(params);
    for i in index + 1..plen {
        if registered_exact(rt, tuple::item(params, i), &TYPEVARTUPLE_TYPE) {
            let alias = repr::to_str(rt, args[0])?;
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "More than one TypeVarTuple parameter in {}",
                    *Gc::<Str>::downcast(alias).expect("str")
                ),
            ));
        }
    }
    let mut left = index;
    let mut right = plen - index - 1;
    let mut variable = None;
    for i in 0..alen {
        let arg = tuple::item(values, i);
        if Gc::<Type>::downcast(arg).is_some() {
            continue;
        }
        let key = intern::intern_static(rt, "__typing_unpacked_tuple_args__")?;
        if let Some(subargs) = attribute::getattr_opt(rt, arg, key)?.and_then(Gc::<Tuple>::exact)
            && tuple::len(subargs) == 2
            && tuple::item(subargs, 1) == Value::ELLIPSIS
        {
            if variable.is_some() {
                return Err(rt.raise(
                    Exc::TypeError,
                    "More than one unpacked arbitrary-length tuple argument",
                ));
            }
            variable = Some((i, tuple::item(subargs, 0)));
        }
    }
    if let Some((i, _)) = variable {
        left = left.min(i);
        right = right.min(alen - i - 1);
    } else if left + right > alen {
        let alias = repr::to_str(rt, args[0])?;
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "Too few arguments for {}; actual {alen}, expected at least {}",
                *Gc::<Str>::downcast(alias).expect("str"),
                plen - 1
            ),
        ));
    }
    let replacement = if left == alen - right && has_default(rt, this)? == Value::TRUE {
        let default = default(rt, this)?;
        let key = intern::intern_static(rt, "__args__")?;
        attribute::getattr_opt(rt, default, key)?.unwrap_or(default)
    } else {
        let items = (left..alen - right)
            .map(|i| tuple::item(values, i))
            .collect::<Vec<_>>();
        tuple::from_slice(rt, &items)?
    };
    let output = list::from_slice(rt, &[])?;
    let result = Gc::<list::List>::exact(output).expect("list");
    for i in 0..left {
        list::append(rt, result, tuple::item(values, i))?;
    }
    let fill = variable.map_or(Value::NONE, |(_, fill)| fill);
    for _ in left..index {
        list::append(rt, result, fill)?;
    }
    list::append(rt, result, replacement)?;
    for _ in right..plen - index - 1 {
        list::append(rt, result, fill)?;
    }
    for i in alen - right..alen {
        list::append(rt, result, tuple::item(values, i))?;
    }
    let tuple_type = rt.ty(BuiltinType::Tuple).value(rt);
    call::call(rt, tuple_type, &[output], Value::NONE)
}
fn unpack_subscript(rt: &mut Rt, this: Value, arg: Value) -> PyResult<Value> {
    let origin = get(rt, this, ORIGIN);
    if registered_exact(rt, origin, &TYPEVARTUPLE_TYPE) {
        return as_tuple(rt, arg);
    }
    let replacement = container::getitem(rt, origin, arg)?;
    unpack_marker(rt, replacement)
}
fn specialize_class(rt: &mut Rt, this: Value, args: Value) -> PyResult<Value> {
    let params = alias_parameters(rt, this)?;
    let mut args = args;
    for i in 0..tuple::len(params) {
        let param = tuple::item(params, i);
        let key = intern::intern_static(rt, "__typing_prepare_subst__")?;
        if let Some(prepare) = attribute::getattr_opt(rt, param, key)? {
            args = call::call(rt, prepare, &[this, args], Value::NONE)?;
        }
    }
    let values = Gc::<Tuple>::exact(args).expect("prepared arguments");
    let plen = tuple::len(params);
    let alen = tuple::len(values);
    if plen == 0 {
        return Err(rt.raise(Exc::TypeError, "is not a generic class"));
    }
    if alen != plen {
        let name = repr::to_str(rt, this)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "Too {} arguments for {}; actual {alen}, expected {plen}",
                if alen < plen { "few" } else { "many" },
                *Gc::<Str>::downcast(name).expect("str")
            ),
        ));
    }
    let output = list::from_slice(rt, &[])?;
    let list = Gc::<list::List>::exact(output).expect("list");
    for i in 0..plen {
        let param = tuple::item(params, i);
        let arg = tuple::item(values, i);
        if registered_exact(rt, param, &TYPEVARTUPLE_TYPE) {
            list::extend(rt, list, arg)?;
        } else {
            let key = intern::intern_static(rt, "__typing_subst__")?;
            let subst = attribute::getattr(rt, param, key)?;
            let replacement = call::call(rt, subst, &[arg], Value::NONE)?;
            list::append(rt, list, replacement)?;
        }
    }
    let tuple_type = rt.ty(BuiltinType::Tuple).value(rt);
    let args = call::call(rt, tuple_type, &[output], Value::NONE)?;
    make_alias(rt, this, args)
}
