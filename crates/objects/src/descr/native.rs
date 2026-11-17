//! The namespaces of the `NativeFunction`-family types: `builtin_function_or_method`,
//! `method_descriptor`, `classmethod_descriptor`, `wrapper_descriptor` and
//! `getset_descriptor`.

use abi::{ObjKind, Value};

use crate::error::{Exc, PyResult};
use crate::layout::Gc;
use crate::names::Name;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::typeobj::{MethodDef, MethodKind, NativeFn, Type};
use crate::{attribute, string, typeops};

use super::bound::new_method_wrapper;
use super::{
    Callee, NativeFunction, alloc_native, call_native, check_class_receiver, check_receiver,
    def_doc, def_signature, get_arguments, identity_hash, int_result, text_result,
};

/// The namespace of `builtin_function_or_method`.
pub(super) static BUILTIN_FUNCTION_METHODS: &[MethodDef] = &[
    MethodDef::method("__call__", NativeFn::Keywords(native_call))
        .with_doc("Call self as a function."),
    MethodDef::method("__repr__", NativeFn::NoArgs(builtin_repr)).with_doc("Return repr(self)."),
    MethodDef::method("__eq__", NativeFn::OneArg(builtin_eq)).with_doc("Return self==value."),
    MethodDef::method("__ne__", NativeFn::OneArg(builtin_ne)).with_doc("Return self!=value."),
    MethodDef::method("__lt__", NativeFn::OneArg(unordered)).with_doc("Return self<value."),
    MethodDef::method("__le__", NativeFn::OneArg(unordered)).with_doc("Return self<=value."),
    MethodDef::method("__gt__", NativeFn::OneArg(unordered)).with_doc("Return self>value."),
    MethodDef::method("__ge__", NativeFn::OneArg(unordered)).with_doc("Return self>=value."),
    MethodDef::method("__hash__", NativeFn::NoArgs(builtin_hash)).with_doc("Return hash(self)."),
    MethodDef::getter("__name__", native_name),
    MethodDef::getter("__qualname__", native_qualname),
    MethodDef::getter("__self__", builtin_self),
    MethodDef::getset("__module__", builtin_module, builtin_set_module).as_member(),
    MethodDef::getter("__doc__", native_doc),
    MethodDef::getter("__text_signature__", native_signature),
    MethodDef::method("__reduce__", NativeFn::NoArgs(builtin_reduce))
        .with_doc("Helper for pickle."),
];

/// The namespace of `method_descriptor`.
pub(super) static METHOD_DESCRIPTOR_METHODS: &[MethodDef] = &[
    MethodDef::method("__call__", NativeFn::Keywords(native_call))
        .with_doc("Call self as a function."),
    MethodDef::method(
        "__get__",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: method_get,
        },
    )
    .with_doc("Return an attribute of instance, which is of type owner."),
    MethodDef::method("__repr__", NativeFn::NoArgs(method_repr)).with_doc("Return repr(self)."),
    MethodDef::getter("__name__", native_name).as_member(),
    MethodDef::getter("__qualname__", native_qualname),
    MethodDef::getter("__objclass__", native_objclass).as_member(),
    MethodDef::getter("__doc__", native_doc),
    MethodDef::getter("__text_signature__", native_signature),
    MethodDef::method("__reduce__", NativeFn::NoArgs(descriptor_reduce))
        .with_doc("Helper for pickle."),
];

/// The namespace of `classmethod_descriptor`.
pub(super) static CLASS_METHOD_DESCRIPTOR_METHODS: &[MethodDef] = &[
    MethodDef::method("__call__", NativeFn::Keywords(native_call))
        .with_doc("Call self as a function."),
    MethodDef::method(
        "__get__",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: class_method_get,
        },
    )
    .with_doc("Return an attribute of instance, which is of type owner."),
    MethodDef::method("__repr__", NativeFn::NoArgs(method_repr)).with_doc("Return repr(self)."),
    MethodDef::getter("__name__", native_name).as_member(),
    MethodDef::getter("__qualname__", native_qualname),
    MethodDef::getter("__objclass__", native_objclass).as_member(),
    MethodDef::getter("__doc__", native_doc),
    MethodDef::getter("__text_signature__", native_signature),
];

/// The namespace of `wrapper_descriptor`.
pub(super) static WRAPPER_DESCRIPTOR_METHODS: &[MethodDef] = &[
    MethodDef::method("__call__", NativeFn::Keywords(native_call))
        .with_doc("Call self as a function."),
    MethodDef::method(
        "__get__",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: wrapper_get,
        },
    )
    .with_doc("Return an attribute of instance, which is of type owner."),
    MethodDef::method("__repr__", NativeFn::NoArgs(wrapper_repr)).with_doc("Return repr(self)."),
    MethodDef::getter("__name__", native_name).as_member(),
    MethodDef::getter("__qualname__", native_qualname),
    MethodDef::getter("__objclass__", native_objclass).as_member(),
    MethodDef::getter("__doc__", native_doc),
    MethodDef::getter("__text_signature__", native_signature),
    MethodDef::method("__reduce__", NativeFn::NoArgs(descriptor_reduce))
        .with_doc("Helper for pickle."),
];

/// The namespace of `getset_descriptor`.
pub(super) static GETSET_DESCRIPTOR_METHODS: &[MethodDef] = &[
    MethodDef::method(
        "__get__",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: getset_get,
        },
    )
    .with_doc("Return an attribute of instance, which is of type owner."),
    MethodDef::method(
        "__set__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: getset_set,
        },
    )
    .with_doc("Set an attribute of instance to value."),
    MethodDef::method("__delete__", NativeFn::OneArg(getset_delete))
        .with_doc("Delete an attribute of instance."),
    MethodDef::method("__repr__", NativeFn::NoArgs(getset_repr)).with_doc("Return repr(self)."),
    MethodDef::getter("__name__", native_name).as_member(),
    MethodDef::getter("__qualname__", native_qualname),
    MethodDef::getter("__objclass__", native_objclass).as_member(),
    MethodDef::getter("__doc__", native_doc),
];

/// The native function a method of these types receives (the descriptor checked it).
fn this_native(value: Value) -> Gc<NativeFunction> {
    Gc::<NativeFunction>::downcast(value).expect("the descriptor checked the receiver")
}

/// `f(*args, **kwargs)`.
fn native_call(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    call_native(rt, this_native(this), args, kwnames)
}

/// The owner's name for descriptor reprs and messages.
fn owner_name(function: Gc<NativeFunction>) -> String {
    function
        .owner()
        .map_or_else(|| "?".to_owned(), |owner| owner.display_name().to_string())
}

/// True when a builtin's `__self__` makes it a plain function (`<built-in function f>`).
fn is_free_function(rt: &Rt, bound: Value) -> bool {
    bound.is_none()
        || bound.is_unbound()
        || rt.type_of(bound).layout().kind == Some(ObjKind::Module)
}

/// The type a static method of a builtin type belongs to (`bytes.maketrans`): CPython's
/// `m_self` for a `METH_STATIC` function, which `__self__` hides as `None` but `repr` and
/// `__reduce__` use.
fn static_owner(function: Gc<NativeFunction>) -> Option<Gc<Type>> {
    if matches!(function.def().kind, MethodKind::StaticMethod(_)) {
        function.owner()
    } else {
        None
    }
}

/// The receiver `repr` and `__reduce__` report: the bound object, or a static method's type.
fn reported_self(rt: &Rt, function: Gc<NativeFunction>) -> Value {
    static_owner(function).map_or_else(|| function.bound(), |owner| owner.value(rt))
}

/// `repr(builtin)`.
fn builtin_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let function = this_native(this);
    let (name, bound) = (function.def().name, reported_self(rt, function));
    if is_free_function(rt, bound) {
        return text_result(rt, format_args!("<built-in function {name}>"));
    }
    let address = bound.id();
    let text = format!(
        "<built-in method {name} of {} object at {address:#x}>",
        rt.type_name(bound)
    );
    string::from_str(rt, &text)
}

/// True when `a` and `b` are the same definition bound to the same receiver.
fn same_builtin(a: Gc<NativeFunction>, other: Value) -> Option<bool> {
    let b = Gc::<NativeFunction>::downcast(other)?;
    if b.ty() != a.ty() {
        return None;
    }
    Some(core::ptr::eq(a.def(), b.def()) && a.bound() == b.bound())
}

/// `builtin == other`.
fn builtin_eq(_rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    Ok(same_builtin(this_native(this), other).map_or(Value::NOT_IMPLEMENTED, Value::from_bool))
}

/// `builtin != other`.
fn builtin_ne(_rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    Ok(same_builtin(this_native(this), other)
        .map_or(Value::NOT_IMPLEMENTED, |same| Value::from_bool(!same)))
}

/// Orderings: `NotImplemented`.
const fn unordered(_rt: &mut Rt, _this: Value, _other: Value) -> PyResult<Value> {
    Ok(Value::NOT_IMPLEMENTED)
}

/// `hash(builtin)`: the receiver's identity mixed with the definition's.
fn builtin_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let function = this_native(this);
    let definition = core::ptr::from_ref(function.def()) as usize as u64;
    let hash = identity_hash(function.bound()) ^ definition.rotate_right(4) as i64;
    int_result(rt, if hash == -1 { -2 } else { hash })
}

/// `__name__`.
fn native_name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    string::from_str(rt, this_native(this).def().name)
}

/// `__qualname__`.
fn native_qualname(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let qualified = Callee::of(this_native(this)).qualified(rt);
    string::from_str(rt, &qualified)
}

/// `__self__` of a builtin.
fn builtin_self(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    let bound = this_native(this).bound();
    Ok(if bound.is_unbound() {
        Value::NONE
    } else {
        bound
    })
}

/// `__module__` of a builtin: the name of the module it belongs to, else `None`.
/// Assigns (or, with `None`, deletes: it then reads `None`) `builtin.__module__`.
fn builtin_set_module(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let function = this_native(this);
    function
        .module
        .set(rt, function, value.unwrap_or(Value::MISSING));
    Ok(())
}

fn builtin_module(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let assigned = this_native(this).module.get();
    if assigned.is_missing() {
        return Ok(Value::NONE);
    }
    if !assigned.is_unbound() {
        return Ok(assigned);
    }
    if let Some(owner) = static_owner(this_native(this)) {
        return Ok(typeops::type_module(rt, owner)?.unwrap_or(Value::NONE));
    }
    let bound = this_native(this).bound();
    if bound.is_unbound() || rt.type_of(bound).layout().kind != Some(ObjKind::Module) {
        return Ok(Value::NONE);
    }
    let name = rt.name(Name::DunderName);
    Ok(attribute::getattr_opt(rt, bound, name)?.unwrap_or(Value::NONE))
}

/// `__objclass__`: the owner type.
fn native_objclass(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this_native(this)
        .owner()
        .map_or(Value::NONE, |owner| owner.value(rt)))
}

/// `__doc__`.
fn native_doc(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let function = this_native(this);
    def_doc(rt, function.def(), function.owner(), function.bound())
}

/// `__text_signature__`.
fn native_signature(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let function = this_native(this);
    def_signature(rt, function.def(), function.owner(), function.bound())
}

/// `<method 'name' of 'Owner' objects>`.
fn method_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    descriptor_repr(rt, "method", this)
}

/// `<slot wrapper 'name' of 'Owner' objects>`.
fn wrapper_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    descriptor_repr(rt, "slot wrapper", this)
}

/// `<attribute 'name' of 'Owner' objects>`.
fn getset_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    descriptor_repr(rt, "attribute", this)
}

/// `<kind 'name' of 'Owner' objects>`; CPython 3.15 omits the owner when it is `object`.
fn descriptor_repr(rt: &mut Rt, kind: &str, this: Value) -> PyResult<Value> {
    let function = this_native(this);
    let name = function.def().name;
    let text = if function.owner() == Some(rt.ty(BuiltinType::Object)) {
        format!("<{kind} '{name}'>")
    } else {
        format!("<{kind} '{name}' of '{}' objects>", owner_name(function))
    };
    string::from_str(rt, &text)
}

/// `method_descriptor.__get__(instance, owner)`: the descriptor itself on a class, else a
/// builtin method bound to `instance`.
fn method_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (instance, owner) = get_arguments(rt, args)?;
    method_get_core(rt, this, instance, owner)
}

/// The descriptor-protocol core of [`method_get`]: `instance` is absent for access on the class.
pub(super) fn method_get_core(
    rt: &mut Rt,
    this: Value,
    instance: Option<Value>,
    _: Option<Value>,
) -> PyResult<Value> {
    let function = this_native(this);
    let Some(instance) = instance else {
        return Ok(this);
    };
    let callee = Callee::of(function);
    check_receiver(rt, &callee, instance)?;
    alloc_native(
        rt,
        BuiltinType::BuiltinFunction,
        callee.def,
        callee.owner,
        instance,
    )
}

/// `classmethod_descriptor.__get__(instance, owner)`: a builtin method bound to the class.
fn class_method_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (instance, owner) = get_arguments(rt, args)?;
    class_method_get_core(rt, this, instance, owner)
}

/// The descriptor-protocol core of [`class_method_get`]: `instance` is absent for access on the class.
pub(super) fn class_method_get_core(
    rt: &mut Rt,
    this: Value,
    instance: Option<Value>,
    owner: Option<Value>,
) -> PyResult<Value> {
    let function = this_native(this);
    let class = match (owner, instance) {
        (Some(owner), _) => owner,
        (None, Some(instance)) => rt.type_of(instance).value(rt),
        (None, None) => unreachable!("get_arguments rejects two Nones"),
    };
    let callee = Callee::of(function);
    check_class_receiver(rt, &callee, class)?;
    alloc_native(
        rt,
        BuiltinType::BuiltinFunction,
        callee.def,
        callee.owner,
        class,
    )
}

/// `wrapper_descriptor.__get__(instance, owner)`: a `method-wrapper` bound to `instance`.
fn wrapper_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (instance, owner) = get_arguments(rt, args)?;
    wrapper_get_core(rt, this, instance, owner)
}

/// The descriptor-protocol core of [`wrapper_get`]: `instance` is absent for access on the class.
pub(super) fn wrapper_get_core(
    rt: &mut Rt,
    this: Value,
    instance: Option<Value>,
    _: Option<Value>,
) -> PyResult<Value> {
    let function = this_native(this);
    let Some(instance) = instance else {
        return Ok(this);
    };
    check_receiver(rt, &Callee::of(function), instance)?;
    new_method_wrapper(rt, this, instance)
}

/// `getset_descriptor.__get__(instance, owner)`: the getter's result.
fn getset_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (instance, owner) = get_arguments(rt, args)?;
    getset_get_core(rt, this, instance, owner)
}

/// The descriptor-protocol core of [`getset_get`]: `instance` is absent for access on the class.
pub(super) fn getset_get_core(
    rt: &mut Rt,
    this: Value,
    instance: Option<Value>,
    _: Option<Value>,
) -> PyResult<Value> {
    let function = this_native(this);
    let Some(instance) = instance else {
        return Ok(this);
    };
    let callee = Callee::of(function);
    check_receiver(rt, &callee, instance)?;
    match callee.def.kind {
        MethodKind::Getter(get) | MethodKind::GetSet(get, _) => get(rt, instance),
        MethodKind::ForeignGetSet(get, _) => get(rt, callee.def, instance),
        _ => Err(rt.raise(Exc::SystemError, "getset descriptor without a getter")),
    }
}

/// Runs the setter of a getset descriptor (`None` deletes).
fn getset_store(
    rt: &mut Rt,
    this: Value,
    instance: Value,
    value: Option<Value>,
) -> PyResult<Value> {
    let function = this_native(this);
    let callee = Callee::of(function);
    check_receiver(rt, &callee, instance)?;
    match callee.def.kind {
        MethodKind::GetSet(_, set) => set(rt, instance, value).map(|()| Value::NONE),
        MethodKind::ForeignGetSet(_, set) => {
            set(rt, callee.def, instance, value).map(|()| Value::NONE)
        }
        _ => Err(rt.raise(
            Exc::AttributeError,
            format_args!(
                "attribute '{}' of '{}' objects is not writable",
                callee.def.name,
                owner_name(function)
            ),
        )),
    }
}

/// `getset_descriptor.__set__(instance, value)`.
fn getset_set(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    getset_store(rt, this, args[0], Some(args[1]))
}

/// `getset_descriptor.__delete__(instance)`.
fn getset_delete(rt: &mut Rt, this: Value, instance: Value) -> PyResult<Value> {
    getset_store(rt, this, instance, None)
}

/// `descriptor.__reduce__()`: `(getattr, (owner, name))`.
fn descriptor_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let function = this_native(this);
    let owner = function
        .owner()
        .map_or(Value::NONE, |owner| owner.value(rt));
    let name = string::from_str(rt, function.def().name)?;
    typeops::getattr_reduction(rt, owner, name)
}

/// `builtin.__reduce__()`: the bare name for a free function, else
/// `(getattr, (self, name))`.
fn builtin_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let function = this_native(this);
    let name = string::from_str(rt, function.def().name)?;
    let bound = reported_self(rt, function);
    if is_free_function(rt, bound) {
        return Ok(name);
    }
    typeops::getattr_reduction(rt, bound, name)
}
