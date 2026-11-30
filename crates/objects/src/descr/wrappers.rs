//! `staticmethod` and `classmethod`: wrappers around a callable that change how it binds.
//!
//! Fields: the callable, then the instance `__dict__` (both types have one, like CPython,
//! where `__init__` copies `__module__`, `__name__`, `__qualname__` and `__doc__` of the
//! callable into it).

use abi::Value;

use crate::attrs;
use crate::call::call;
use crate::dict::{self, Dict};
use crate::error::{Exc, PyResult};
use crate::layout::Gc;
use crate::names::Name;
use crate::number::truthy;
use crate::registry::BuiltinType;
use crate::repr;
use crate::runtime::Rt;
use crate::string;
use crate::typeobj::{MethodDef, NativeFn, Type};
use crate::typeops::{Text, keyword_count};
use crate::{attribute, instance, intern};

use super::{get_arguments, instance_of, new_bound_method};

/// Number of fields of `staticmethod` and `classmethod` instances.
pub(super) const FIELDS: u16 = 2;
/// Field holding the wrapped callable.
pub(super) const CALLABLE: usize = 0;
/// Field holding the instance `__dict__`.
pub(super) const DICT_FIELD: u16 = 1;

/// The namespace of `staticmethod`.
pub(super) static STATIC_METHOD_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(wrapper_new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__init__", NativeFn::Keywords(static_init))
        .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
    MethodDef::method(
        "__get__",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: static_get,
        },
    )
    .with_doc("Return an attribute of instance, which is of type owner."),
    MethodDef::method("__call__", NativeFn::Keywords(static_call))
        .with_doc("Call self as a function."),
    MethodDef::method("__repr__", NativeFn::NoArgs(static_repr)).with_doc("Return repr(self)."),
    MethodDef::getter("__func__", func_getter).as_member(),
    MethodDef::getter("__wrapped__", func_getter).as_member(),
    MethodDef::getter("__isabstractmethod__", wrapped_is_abstract),
    MethodDef::getset("__dict__", attrs::dict_get, attrs::dict_set),
    MethodDef::getset("__annotations__", annotations_get, annotations_set),
    MethodDef::getset("__annotate__", annotate_get, annotate_set),
];

/// The namespace of `classmethod`.
pub(super) static CLASS_METHOD_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(wrapper_new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__init__", NativeFn::Keywords(class_init))
        .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
    MethodDef::method(
        "__get__",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: class_get,
        },
    )
    .with_doc("Return an attribute of instance, which is of type owner."),
    MethodDef::method("__repr__", NativeFn::NoArgs(class_repr)).with_doc("Return repr(self)."),
    MethodDef::getter("__func__", func_getter).as_member(),
    MethodDef::getter("__wrapped__", func_getter).as_member(),
    MethodDef::getter("__isabstractmethod__", wrapped_is_abstract),
    MethodDef::getset("__dict__", attrs::dict_get, attrs::dict_set),
    MethodDef::getset("__annotations__", annotations_get, annotations_set),
    MethodDef::getset("__annotate__", annotate_get, annotate_set),
];

/// A new `staticmethod` around `callable` (for builtin static methods).
///
/// Like `staticmethod(callable)` in 3.15, its instance dict holds the callable's
/// `__module__`, `__name__`, `__qualname__` and `__doc__` (`identity`, built by the caller
/// from the definition without running attribute lookups, so it works during bootstrap).
pub(super) fn new_static_method(
    rt: &mut Rt,
    callable: Value,
    identity: [Value; 4],
) -> PyResult<Value> {
    new_wrapper(rt, BuiltinType::StaticMethod, callable, identity)
}

/// A new `staticmethod` or `classmethod` (`kind`) around `callable`, with `identity` as in
/// [`new_static_method`].
pub(super) fn new_wrapper(
    rt: &mut Rt,
    kind: BuiltinType,
    callable: Value,
    identity: [Value; 4],
) -> PyResult<Value> {
    let class = rt.ty(kind);
    let wrapper = instance::new(rt, class)?;
    instance_of(wrapper).fields().set(rt, CALLABLE, callable);
    let namespace = dict::new(rt)?;
    let map = Gc::<Dict>::downcast(namespace).expect("dict::new returns a dict");
    for (name, value) in [Name::Module, Name::DunderName, Name::QualName, Name::Doc]
        .into_iter()
        .zip(identity)
    {
        let key = rt.name(name);
        dict::setitem(rt, map, key, value)?;
    }
    instance_of(wrapper)
        .fields()
        .set(rt, usize::from(DICT_FIELD), namespace);
    Ok(wrapper)
}

/// Copies `__module__`, `__name__`, `__qualname__` and `__doc__` of `callable` into the
/// wrapper's instance dict (CPython's `functools_wraps`).
fn copy_identity(rt: &mut Rt, wrapper: Value, callable: Value) -> PyResult<()> {
    for name in [Name::Module, Name::DunderName, Name::QualName, Name::Doc] {
        let key = rt.name(name);
        if let Some(value) = attribute::getattr_opt(rt, callable, key)? {
            attribute::setattr(rt, wrapper, key, value)?;
        }
    }
    Ok(())
}

/// The callable a `staticmethod` or `classmethod` instance wraps (`None` before `__init__`).
pub(super) fn callable_of(this: Value) -> Value {
    let callable = instance_of(this).fields().get(CALLABLE);
    if callable.is_unbound() {
        Value::NONE
    } else {
        callable
    }
}

/// `staticmethod.__new__` / `classmethod.__new__`: an empty wrapper of `cls`.
fn wrapper_new(rt: &mut Rt, cls: Value, _args: &[Value], _kwnames: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(cls).expect("the descriptor passes a class");
    instance::new(rt, class)
}

/// `__init__(callable)`: stores the callable and copies its identifying attributes into
/// the instance dict (CPython's `functools_wraps`).
fn init_wrapper(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    kwnames: Value,
    type_name: &str,
) -> PyResult<Value> {
    if keyword_count(kwnames) != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("{type_name}() takes no keyword arguments"),
        ));
    }
    if args.len() != 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("{type_name} expected 1 argument, got {}", args.len()),
        ));
    }
    let callable = args[0];
    instance_of(this).fields().set(rt, CALLABLE, callable);
    copy_identity(rt, this, callable)?;
    Ok(Value::NONE)
}

/// `staticmethod.__init__(callable)`.
fn static_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    init_wrapper(rt, this, args, kwnames, "staticmethod")
}

/// `classmethod.__init__(callable)`.
fn class_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    init_wrapper(rt, this, args, kwnames, "classmethod")
}

/// `staticmethod.__get__(instance, owner)`: the callable itself.
fn static_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (instance, owner) = get_arguments(rt, args)?;
    static_get_core(rt, this, instance, owner)
}

/// The descriptor-protocol core of [`static_get`]: `instance` is absent for access on the class.
pub(super) fn static_get_core(
    _rt: &mut Rt,
    this: Value,
    _instance: Option<Value>,
    _owner: Option<Value>,
) -> PyResult<Value> {
    Ok(callable_of(this))
}

/// `staticmethod(*args, **kwargs)`: calls the callable.
fn static_call(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    call(rt, callable_of(this), args, kwnames)
}

/// `classmethod.__get__(instance, owner)`: the callable bound to the class (`owner`, or the
/// instance's type).
fn class_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (instance, owner) = get_arguments(rt, args)?;
    class_get_core(rt, this, instance, owner)
}

/// The descriptor-protocol core of [`class_get`]: `instance` is absent for access on the class.
pub(super) fn class_get_core(
    rt: &mut Rt,
    this: Value,
    instance: Option<Value>,
    owner: Option<Value>,
) -> PyResult<Value> {
    let class = match (owner, instance) {
        (Some(owner), _) => owner,
        (None, Some(instance)) => rt.type_of(instance).value(rt),
        (None, None) => unreachable!("get_arguments rejects two Nones"),
    };
    new_bound_method(rt, callable_of(this), class)
}

/// `<staticmethod(repr(callable))>` and the classmethod form.
fn wrapper_repr(rt: &mut Rt, this: Value, type_name: &str) -> PyResult<Value> {
    let shown = repr::repr(rt, callable_of(this))?;
    string::from_str(rt, &format!("<{type_name}({})>", Text(shown)))
}

/// `repr(staticmethod)`.
fn static_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    wrapper_repr(rt, this, "staticmethod")
}

/// `repr(classmethod)`.
fn class_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    wrapper_repr(rt, this, "classmethod")
}

/// `__func__` / `__wrapped__`.
fn func_getter(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(callable_of(this))
}

/// `__isabstractmethod__`: the callable's, as a bool.
fn wrapped_is_abstract(rt: &mut Rt, this: Value) -> PyResult<Value> {
    is_abstract(rt, callable_of(this)).map(Value::from_bool)
}

/// True when `value.__isabstractmethod__` exists and is true (CPython's
/// `_PyObject_IsAbstract`).
pub(super) fn is_abstract(rt: &mut Rt, value: Value) -> PyResult<bool> {
    if value.is_none() {
        return Ok(false);
    }
    let key = intern::intern_static(rt, "__isabstractmethod__")?;
    match attribute::getattr_opt(rt, value, key)? {
        Some(flag) => truthy(rt, flag),
        None => Ok(false),
    }
}

/// An attribute of the wrapper that defaults to the callable's and is cached in the
/// instance dict (CPython's `descriptor_get_wrapped_attribute`).
fn wrapped_attribute(rt: &mut Rt, this: Value, name: Name) -> PyResult<Value> {
    let key = rt.name(name);
    let namespace = attrs::instance_dict(rt, this)?.expect("wrappers have a dict field");
    if let Some(value) = dict::lookup(rt, namespace, key)? {
        return Ok(value);
    }
    let value = attribute::getattr(rt, callable_of(this), key)?;
    dict::setitem(rt, namespace, key, value)?;
    Ok(value)
}

/// Sets or deletes such an attribute in the instance dict.
fn set_wrapped_attribute(
    rt: &mut Rt,
    this: Value,
    name: Name,
    value: Option<Value>,
) -> PyResult<()> {
    let key = rt.name(name);
    let namespace = attrs::instance_dict(rt, this)?.expect("wrappers have a dict field");
    if let Some(value) = value {
        dict::setitem(rt, namespace, key, value)
    } else {
        if dict::lookup(rt, namespace, key)?.is_none() {
            return Err(rt.raise(Exc::AttributeError, key));
        }
        dict::delitem(rt, namespace, key)
    }
}

/// `__annotations__`.
fn annotations_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    wrapped_attribute(rt, this, Name::Annotations)
}

/// `__annotations__ = value`.
fn annotations_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    set_wrapped_attribute(rt, this, Name::Annotations, value)
}

/// `__annotate__`.
fn annotate_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    wrapped_attribute(rt, this, Name::Annotate)
}

/// `__annotate__ = value`.
fn annotate_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    set_wrapped_attribute(rt, this, Name::Annotate, value)
}
