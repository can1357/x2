//! `method` (a function bound to an instance) and `method-wrapper` (a slot wrapper bound to
//! an instance): the `BoundMethod` family.

use abi::Value;

use crate::attribute;
use crate::call::call_with_self;
use crate::error::{Exc, PyResult};
use crate::hashing;
use crate::layout::Gc;
use crate::mro;
use crate::names::{Name, Slot};
use crate::registry::BuiltinType;
use crate::repr;
use crate::runtime::Rt;
use crate::slots;
use crate::string::{self, Str};
use crate::typeobj::{MethodDef, NativeFn, Type};
use crate::typeops::{self, Text, attribute_key, keyword_count};

use super::{
    BoundMethod, Callee, NativeFunction, def_doc, def_signature, get_arguments, identity_hash,
    int_result,
};

/// The namespace of `method`.
pub(super) static METHOD_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(method_new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__call__", NativeFn::Keywords(bound_call))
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
    MethodDef::method("__getattribute__", NativeFn::OneArg(method_getattribute))
        .with_doc("Return getattr(self, name)."),
    MethodDef::method("__repr__", NativeFn::NoArgs(method_repr)).with_doc("Return repr(self)."),
    MethodDef::method("__eq__", NativeFn::OneArg(bound_eq)).with_doc("Return self==value."),
    MethodDef::method("__ne__", NativeFn::OneArg(bound_ne)).with_doc("Return self!=value."),
    MethodDef::method("__lt__", NativeFn::OneArg(unordered)).with_doc("Return self<value."),
    MethodDef::method("__le__", NativeFn::OneArg(unordered)).with_doc("Return self<=value."),
    MethodDef::method("__gt__", NativeFn::OneArg(unordered)).with_doc("Return self>value."),
    MethodDef::method("__ge__", NativeFn::OneArg(unordered)).with_doc("Return self>=value."),
    MethodDef::method("__hash__", NativeFn::NoArgs(method_hash)).with_doc("Return hash(self)."),
    MethodDef::getter("__func__", bound_function)
        .as_member()
        .with_doc("the function (or other callable) implementing a method"),
    MethodDef::getter("__self__", bound_receiver)
        .as_member()
        .with_doc("the instance to which a method is bound"),
    MethodDef::getter("__doc__", method_doc),
    MethodDef::method("__reduce__", NativeFn::NoArgs(method_reduce)).with_doc("Helper for pickle."),
];

/// The namespace of `method-wrapper`.
pub(super) static METHOD_WRAPPER_METHODS: &[MethodDef] = &[
    MethodDef::method("__call__", NativeFn::Keywords(bound_call))
        .with_doc("Call self as a function."),
    MethodDef::method("__repr__", NativeFn::NoArgs(wrapper_repr)).with_doc("Return repr(self)."),
    MethodDef::method("__eq__", NativeFn::OneArg(bound_eq)).with_doc("Return self==value."),
    MethodDef::method("__ne__", NativeFn::OneArg(bound_ne)).with_doc("Return self!=value."),
    MethodDef::method("__lt__", NativeFn::OneArg(unordered)).with_doc("Return self<value."),
    MethodDef::method("__le__", NativeFn::OneArg(unordered)).with_doc("Return self<=value."),
    MethodDef::method("__gt__", NativeFn::OneArg(unordered)).with_doc("Return self>value."),
    MethodDef::method("__ge__", NativeFn::OneArg(unordered)).with_doc("Return self>=value."),
    MethodDef::method("__hash__", NativeFn::NoArgs(wrapper_hash)).with_doc("Return hash(self)."),
    MethodDef::getter("__self__", bound_receiver).as_member(),
    MethodDef::getter("__name__", wrapper_name),
    MethodDef::getter("__qualname__", wrapper_qualname),
    MethodDef::getter("__objclass__", wrapper_objclass),
    MethodDef::getter("__doc__", wrapper_doc),
    MethodDef::getter("__text_signature__", wrapper_signature),
    MethodDef::method("__reduce__", NativeFn::NoArgs(wrapper_reduce))
        .with_doc("Helper for pickle."),
];

/// Allocates a bound method of Python type `kind`.
fn alloc_bound(
    rt: &mut Rt,
    kind: BuiltinType,
    function: Value,
    receiver: Value,
) -> PyResult<Value> {
    let class = rt.ty(kind);
    // SAFETY: `function` and `receiver`, the whole content, are written right below, before
    // anything can allocate; until then only this local refers to the object.
    let bound = unsafe { rt.alloc_uninit::<BoundMethod>(class, size_of::<BoundMethod>())? };
    bound.function.set(rt, bound, function);
    bound.receiver.set(rt, bound, receiver);
    Ok(bound.value(rt))
}

/// A `method`: `function` bound to `receiver` (what a Python function's `__get__` and a
/// `classmethod` return).
pub fn new_bound_method(rt: &mut Rt, function: Value, receiver: Value) -> PyResult<Value> {
    alloc_bound(rt, BuiltinType::Method, function, receiver)
}

/// A `method-wrapper`: a slot wrapper bound to `receiver`.
pub(super) fn new_method_wrapper(rt: &mut Rt, wrapper: Value, receiver: Value) -> PyResult<Value> {
    alloc_bound(rt, BuiltinType::MethodWrapper, wrapper, receiver)
}

/// The bound method a method of these types receives.
fn this_bound(value: Value) -> Gc<BoundMethod> {
    Gc::<BoundMethod>::downcast(value).expect("the descriptor checked the receiver")
}

/// The slot wrapper of a `method-wrapper`.
fn wrapper_of(value: Value) -> Gc<NativeFunction> {
    Gc::<NativeFunction>::downcast(this_bound(value).function())
        .expect("method-wrappers wrap a slot wrapper")
}

/// `method(function, instance)`.
fn method_new(rt: &mut Rt, _cls: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    if keyword_count(kwnames) != 0 {
        return Err(rt.raise(Exc::TypeError, "method() takes no keyword arguments"));
    }
    if args.len() != 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("method expected 2 arguments, got {}", args.len()),
        ));
    }
    let (function, instance) = (args[0], args[1]);
    let callable = function.is_func() || rt.type_of(function).slot(Slot::Call).is_some();
    if !callable {
        return Err(rt.raise(Exc::TypeError, "first argument must be callable"));
    }
    if instance.is_none() {
        return Err(rt.raise(Exc::TypeError, "instance must not be None"));
    }
    new_bound_method(rt, function, instance)
}

/// `bound(*args, **kwargs)`: the function with the receiver prepended.
fn bound_call(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let bound = this_bound(this);
    call_with_self(rt, bound.function(), bound.receiver(), args, kwnames)
}

/// `method.__get__(instance, owner)`: the method itself.
fn method_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (instance, owner) = get_arguments(rt, args)?;
    method_get_core(rt, this, instance, owner)
}

/// The descriptor-protocol core of [`method_get`]: `instance` is absent for access on the class.
pub(super) const fn method_get_core(
    _rt: &mut Rt,
    this: Value,
    _instance: Option<Value>,
    _owner: Option<Value>,
) -> PyResult<Value> {
    Ok(this)
}

/// `method.__getattribute__(name)`: attributes of `method` itself, else those of the
/// function.
fn method_getattribute(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let key = attribute_key(rt, name)?;
    let ty = rt.type_of(this);
    if let Some(found) = mro::lookup(ty, key) {
        if slots::is_descriptor(rt, found) {
            let owner = ty.value(rt);
            return slots::descr_get(rt, found, Some(this), owner);
        }
        return Ok(found);
    }
    attribute::getattr(rt, this_bound(this).function(), name)
}

/// `<bound method Qualname of repr(self)>`.
fn method_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let bound = this_bound(this);
    let function = bound.function();
    let mut name = None;
    for attribute_name in [Name::QualName, Name::DunderName] {
        let key = rt.name(attribute_name);
        if let Some(found) = attribute::getattr_opt(rt, function, key)? {
            name = Some(found);
            break;
        }
    }
    let shown = repr::repr(rt, bound.receiver())?;
    let name = name.filter(|&name| Gc::<Str>::downcast(name).is_some());
    let text = match name {
        Some(name) => format!("<bound method {} of {}>", Text(name), Text(shown)),
        None => format!("<bound method ? of {}>", Text(shown)),
    };
    string::from_str(rt, &text)
}

/// True when both are bound methods of the same type with identical function and receiver.
fn same_bound(this: Value, other: Value) -> Option<bool> {
    let (a, b) = (this_bound(this), Gc::<BoundMethod>::downcast(other)?);
    if a.ty() != b.ty() {
        return None;
    }
    Some(a.function() == b.function() && a.receiver() == b.receiver())
}

/// `bound == other`.
fn bound_eq(_rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    Ok(same_bound(this, other).map_or(Value::NOT_IMPLEMENTED, Value::from_bool))
}

/// `bound != other`.
fn bound_ne(_rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    Ok(same_bound(this, other).map_or(Value::NOT_IMPLEMENTED, |same| Value::from_bool(!same)))
}

/// Orderings: `NotImplemented`.
const fn unordered(_rt: &mut Rt, _this: Value, _other: Value) -> PyResult<Value> {
    Ok(Value::NOT_IMPLEMENTED)
}

/// `hash(method)`: the receiver's identity mixed with the function's hash.
fn method_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let bound = this_bound(this);
    let function_hash = hashing::hash(rt, bound.function())?;
    let hash = identity_hash(bound.receiver()) ^ function_hash;
    int_result(rt, if hash == -1 { -2 } else { hash })
}

/// `hash(method_wrapper)`: the receiver's identity mixed with the wrapper's.
fn wrapper_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let bound = this_bound(this);
    let hash = identity_hash(bound.receiver()) ^ identity_hash(bound.function());
    int_result(rt, if hash == -1 { -2 } else { hash })
}

/// `__func__`.
fn bound_function(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this_bound(this).function())
}

/// `__self__`.
fn bound_receiver(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this_bound(this).receiver())
}

/// `method.__doc__`: the function's.
fn method_doc(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let key = rt.name(Name::Doc);
    attribute::getattr(rt, this_bound(this).function(), key)
}

/// `<method-wrapper 'name' of T object at 0x…>`.
fn wrapper_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let receiver = this_bound(this).receiver();
    let name = wrapper_of(this).def().name;
    let address = receiver.id();
    let text = format!(
        "<method-wrapper '{name}' of {} object at {address:#x}>",
        rt.type_name(receiver)
    );
    string::from_str(rt, &text)
}

/// `__name__` of a method-wrapper.
fn wrapper_name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    string::from_str(rt, wrapper_of(this).def().name)
}

/// `__qualname__` of a method-wrapper.
fn wrapper_qualname(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let qualified = Callee::of(wrapper_of(this)).qualified(rt);
    string::from_str(rt, &qualified)
}

/// `__objclass__` of a method-wrapper.
fn wrapper_objclass(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(wrapper_of(this)
        .owner()
        .map_or(Value::NONE, |owner| owner.value(rt)))
}

/// `__doc__` of a method-wrapper.
fn wrapper_doc(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let wrapper = wrapper_of(this);
    def_doc(rt, wrapper.def(), wrapper.owner(), wrapper.bound())
}

/// `__text_signature__` of a method-wrapper.
fn wrapper_signature(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let wrapper = wrapper_of(this);
    def_signature(rt, wrapper.def(), wrapper.owner(), wrapper.bound())
}

/// `method.__reduce__()`: `(getattr, (self, name))`, with `func.__name__` mangled for the
/// class of `self` (`self` itself when it is a class) as CPython 3.15 does.
fn method_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let bound = this_bound(this);
    let receiver = bound.receiver();
    let key = rt.name(Name::DunderName);
    let mut name = attribute::getattr(rt, bound.function(), key)?;
    if Gc::<Str>::downcast(name).is_some() {
        let class = Gc::<Type>::downcast(receiver).unwrap_or_else(|| rt.type_of(receiver));
        if let Some(class_name) = short_type_name(rt, class)? {
            name = typeops::mangle(rt, class_name, name)?;
        }
    }
    typeops::getattr_reduction(rt, receiver, name)
}

/// CPython's `_PyType_Name`: the type's name after its last dot.
fn short_type_name(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Option<Gc<Str>>> {
    let Some(full) = Gc::<Str>::downcast(ty.name.get()) else {
        return Ok(None);
    };
    let points: Vec<u32> = string::code_points(full).collect();
    let Some(dot) = points.iter().rposition(|&code| code == u32::from('.')) else {
        return Ok(Some(full));
    };
    let short = string::from_code_points(rt, &points[dot + 1..])?;
    Ok(Gc::<Str>::downcast(short))
}

/// `method_wrapper.__reduce__()`: `(getattr, (self, name))`.
fn wrapper_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = string::from_str(rt, wrapper_of(this).def().name)?;
    typeops::getattr_reduction(rt, this_bound(this).receiver(), name)
}
