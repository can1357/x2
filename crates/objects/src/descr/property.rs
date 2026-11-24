//! `property`: a data descriptor calling `fget`, `fset` and `fdel`, with CPython 3.14's
//! `__doc__` rules (taken from the getter when not given; kept in the instance dict for
//! subclasses), `__set_name__`, and `getter`/`setter`/`deleter` copies.
//!
//! Fields: `fget`, `fset`, `fdel`, `__doc__`, the name and whether the doc came from the
//! getter. An unset field is `UNBOUND` (CPython's `NULL`).

use abi::Value;

use crate::call::call;
use crate::error::{Exc, PyResult, Raised};
use crate::instance::Instance;
use crate::layout::{Fields, Gc};
use crate::mro;
use crate::names::Name;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::Str;
use crate::tuple;
use crate::typeobj::{MethodDef, NativeFn, Type};
use crate::typeops::{keyword_count, repr_text};
use crate::{attribute, instance};

use super::wrappers::is_abstract;
use super::{get_arguments, instance_of};

/// Number of fields of a property.
pub(super) const FIELDS: u16 = 6;
/// Field holding `fget`.
pub const PROPERTY_GETTER_FIELD: usize = 0;
/// Field holding `fset`.
const FSET: usize = 1;
/// Field holding `fdel`.
const FDEL: usize = 2;
/// Field holding `__doc__`.
const DOC: usize = 3;
/// Field holding the name `__set_name__` gave.
const NAME: usize = 4;
/// Field holding whether `__doc__` was taken from the getter.
const GETTER_DOC: usize = 5;

/// The namespace of `property`.
pub(super) static PROPERTY_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(property_new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__init__", NativeFn::Keywords(property_init))
        .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
    MethodDef::method(
        "__get__",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: property_get,
        },
    )
    .with_doc("Return an attribute of instance, which is of type owner."),
    MethodDef::method(
        "__set__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: property_set,
        },
    )
    .with_doc("Set an attribute of instance to value."),
    MethodDef::method("__delete__", NativeFn::OneArg(property_delete))
        .with_doc("Delete an attribute of instance."),
    MethodDef::method("__set_name__", NativeFn::Keywords(property_set_name))
        .with_doc("Method to set name of a property."),
    MethodDef::method("getter", NativeFn::OneArg(property_getter))
        .with_doc("Descriptor to obtain a copy of the property with a different getter."),
    MethodDef::method("setter", NativeFn::OneArg(property_setter))
        .with_doc("Descriptor to obtain a copy of the property with a different setter."),
    MethodDef::method("deleter", NativeFn::OneArg(property_deleter))
        .with_doc("Descriptor to obtain a copy of the property with a different deleter."),
    MethodDef::getter("fget", property_fget).as_member(),
    MethodDef::getter("fset", property_fset).as_member(),
    MethodDef::getter("fdel", property_fdel).as_member(),
    MethodDef::getset("__doc__", property_doc_get, property_doc_set).as_member(),
    MethodDef::getset("__name__", property_name_get, property_name_set),
    MethodDef::getter("__isabstractmethod__", property_is_abstract),
];

/// The fields of the property a method receives.
fn fields(this: Value) -> Fields {
    instance_of(this).fields()
}

/// A field, `None` when unset.
fn field(this: Value, index: usize) -> Option<Value> {
    let value = fields(this).get(index);
    (!value.is_unbound()).then_some(value)
}

/// `property.__new__(cls, …)`: an empty property of `cls`.
fn property_new(rt: &mut Rt, cls: Value, _args: &[Value], _kwnames: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(cls).expect("the descriptor passes a class");
    instance::new(rt, class)
}

/// Binds `property(fget=None, fset=None, fdel=None, doc=None)`'s arguments.
fn bind_arguments(rt: &mut Rt, args: &[Value], kwnames: Value) -> PyResult<[Option<Value>; 4]> {
    const NAMES: [&str; 4] = ["fget", "fset", "fdel", "doc"];
    let keywords = keyword_count(kwnames);
    let positional = args.len() - keywords;
    if positional > NAMES.len() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "property() takes at most 4 arguments ({} given)",
                args.len()
            ),
        ));
    }
    let mut bound = [None; 4];
    for (slot, &value) in bound.iter_mut().zip(&args[..positional]) {
        *slot = Some(value);
    }
    if let Some(names) = Gc::<tuple::Tuple>::downcast(kwnames) {
        for (index, &value) in args[positional..].iter().enumerate() {
            let name = tuple::item(names, index);
            let text = Gc::<Str>::downcast(name).map_or_default(|text| text.to_string());
            let Some(position) = NAMES.iter().position(|&candidate| candidate == text) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("property() got an unexpected keyword argument '{text}'"),
                ));
            };
            if bound[position].is_some() {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "argument for property() given by name ('{text}') and position ({})",
                        position + 1
                    ),
                ));
            }
            bound[position] = Some(value);
        }
    }
    Ok(bound)
}

/// `property.__init__(fget=None, fset=None, fdel=None, doc=None)`.
fn property_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [fget, fset, fdel, doc] =
        bind_arguments(rt, args, kwnames)?.map(|value| value.filter(|value| !value.is_none()));
    let storage = fields(this);
    for (index, value) in [(PROPERTY_GETTER_FIELD, fget), (FSET, fset), (FDEL, fdel)] {
        storage.set(rt, index, value.unwrap_or(Value::UNBOUND));
    }
    storage.set(rt, NAME, Value::UNBOUND);
    let mut getter_doc = false;
    let mut prop_doc = doc;
    if prop_doc.is_none()
        && let Some(getter) = fget
    {
        let key = rt.name(Name::Doc);
        prop_doc = attribute::getattr_opt(rt, getter, key)?.filter(|doc| !doc.is_none());
        getter_doc = prop_doc.is_some();
    }
    storage.set(rt, GETTER_DOC, Value::from_bool(getter_doc));
    if rt.is_exact(this, BuiltinType::Property) {
        storage.set(rt, DOC, prop_doc.unwrap_or(Value::UNBOUND));
        return Ok(Value::NONE);
    }
    let key = rt.name(Name::Doc);
    match attribute::setattr(rt, this, key, prop_doc.unwrap_or(Value::NONE)) {
        Err(_) if !getter_doc && rt.catch(Exc::AttributeError) => Ok(Value::NONE),
        Err(raised) => Err(raised),
        Ok(()) => Ok(Value::NONE),
    }
}

/// The property's name: from `__set_name__`, else the getter's `__name__`.
fn property_name(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    if let Some(name) = field(this, NAME) {
        return Ok(Some(name));
    }
    let Some(getter) = field(this, PROPERTY_GETTER_FIELD) else {
        return Ok(None);
    };
    let key = rt.name(Name::DunderName);
    attribute::getattr_opt(rt, getter, key)
}

/// `AttributeError: property 'name' of 'Owner' object has no <accessor>`.
fn missing_accessor(rt: &mut Rt, this: Value, instance: Value, accessor: &str) -> Raised {
    let message = (|| -> PyResult<String> {
        let qualname = rt.type_of(instance).qualname.get();
        let qualname = repr_text(rt, qualname)?;
        Ok(match property_name(rt, this)? {
            Some(name) => {
                let name = repr_text(rt, name)?;
                format!("property {name} of {qualname} object has no {accessor}")
            }
            None => format!("property of {qualname} object has no {accessor}"),
        })
    })();
    match message {
        Ok(message) => rt.raise(Exc::AttributeError, message),
        Err(raised) => raised,
    }
}

/// `property.__get__(instance, owner)`: `fget(instance)`, or the property itself on a class.
fn property_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (instance, owner) = get_arguments(rt, args)?;
    property_get_core(rt, this, instance, owner)
}

/// The descriptor-protocol core of [`property_get`]: `instance` is absent for access on the class.
pub(super) fn property_get_core(
    rt: &mut Rt,
    this: Value,
    instance: Option<Value>,
    _: Option<Value>,
) -> PyResult<Value> {
    let Some(instance) = instance else {
        return Ok(this);
    };
    match field(this, PROPERTY_GETTER_FIELD) {
        Some(getter) => call(rt, getter, &[instance], Value::NONE),
        None => Err(missing_accessor(rt, this, instance, "getter")),
    }
}

/// `property.__set__(instance, value)`: `fset(instance, value)`.
fn property_set(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (instance, value) = (args[0], args[1]);
    match field(this, FSET) {
        Some(setter) => call(rt, setter, &[instance, value], Value::NONE).map(|_| Value::NONE),
        None => Err(missing_accessor(rt, this, instance, "setter")),
    }
}

/// `property.__delete__(instance)`: `fdel(instance)`.
fn property_delete(rt: &mut Rt, this: Value, instance: Value) -> PyResult<Value> {
    match field(this, FDEL) {
        Some(deleter) => call(rt, deleter, &[instance], Value::NONE).map(|_| Value::NONE),
        None => Err(missing_accessor(rt, this, instance, "deleter")),
    }
}

/// `property.__set_name__(owner, name)`.
fn property_set_name(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let positional = args.len() - keyword_count(kwnames);
    if keyword_count(kwnames) != 0 {
        return Err(rt.raise(Exc::TypeError, "__set_name__() takes no keyword arguments"));
    }
    if positional != 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("__set_name__() takes 2 positional arguments but {positional} were given"),
        ));
    }
    fields(this).set(rt, NAME, args[1]);
    Ok(Value::NONE)
}

/// Which accessor a copy replaces.
#[derive(Clone, Copy)]
enum Accessor {
    Get,
    Set,
    Delete,
}

/// `type(self)(fget, fset, fdel, doc)` with one accessor replaced (CPython's
/// `property_copy`); the name carries over.
fn property_copy(rt: &mut Rt, this: Value, accessor: Accessor, function: Value) -> PyResult<Value> {
    let current = |index| field(this, index).unwrap_or(Value::NONE);
    let replace = |index| {
        if function.is_none() {
            current(index)
        } else {
            function
        }
    };
    let (fget, fset, fdel) = match accessor {
        Accessor::Get => (replace(PROPERTY_GETTER_FIELD), current(FSET), current(FDEL)),
        Accessor::Set => (current(PROPERTY_GETTER_FIELD), replace(FSET), current(FDEL)),
        Accessor::Delete => (current(PROPERTY_GETTER_FIELD), current(FSET), replace(FDEL)),
    };
    let getter_doc = fields(this).get(GETTER_DOC) == Value::TRUE;
    let doc = if getter_doc && !fget.is_none() {
        Value::NONE
    } else {
        current(DOC)
    };
    let class = rt.type_of(this).value(rt);
    let copy = call(rt, class, &[fget, fset, fdel, doc], Value::NONE)?;
    let property = rt.ty(BuiltinType::Property);
    if mro::is_subtype(rt.type_of(copy), property) {
        let name = fields(this).get(NAME);
        fields(copy).set(rt, NAME, name);
    }
    Ok(copy)
}

/// `property.getter(fget)`.
fn property_getter(rt: &mut Rt, this: Value, function: Value) -> PyResult<Value> {
    property_copy(rt, this, Accessor::Get, function)
}

/// `property.setter(fset)`.
fn property_setter(rt: &mut Rt, this: Value, function: Value) -> PyResult<Value> {
    property_copy(rt, this, Accessor::Set, function)
}

/// `property.deleter(fdel)`.
fn property_deleter(rt: &mut Rt, this: Value, function: Value) -> PyResult<Value> {
    property_copy(rt, this, Accessor::Delete, function)
}

/// The getter of a `property` instance (`None` when it has none or `value` is no property
/// instance), for attribute caches (objects-api §15.3).
pub fn cached_getter(value: Value) -> Option<Value> {
    Gc::<Instance>::downcast(value)?;
    field(value, PROPERTY_GETTER_FIELD)
}

/// The setter of a `property` instance (`None` when it has none or `value` is no property
/// instance), for attribute caches (objects-api §15.3).
pub fn cached_setter(value: Value) -> Option<Value> {
    Gc::<Instance>::downcast(value)?;
    field(value, FSET)
}

/// `fget`.
fn property_fget(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(this, PROPERTY_GETTER_FIELD).unwrap_or(Value::NONE))
}

/// `fset`.
fn property_fset(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(this, FSET).unwrap_or(Value::NONE))
}

/// `fdel`.
fn property_fdel(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(this, FDEL).unwrap_or(Value::NONE))
}

/// `__doc__`.
fn property_doc_get(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(this, DOC).unwrap_or(Value::NONE))
}

/// `__doc__ = value` (deleting leaves `None`).
fn property_doc_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    fields(this).set(rt, DOC, value.unwrap_or(Value::UNBOUND));
    Ok(())
}

/// `__name__`: the name, or `AttributeError` when there is none.
fn property_name_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    match property_name(rt, this)? {
        Some(name) => Ok(name),
        None => Err(rt.raise(
            Exc::AttributeError,
            format_args!(
                "'{}' object has no attribute '__name__'",
                rt.type_name(this)
            ),
        )),
    }
}

/// `__name__ = value`.
fn property_name_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    fields(this).set(rt, NAME, value.unwrap_or(Value::UNBOUND));
    Ok(())
}

/// `__isabstractmethod__`: true when an accessor is abstract.
fn property_is_abstract(rt: &mut Rt, this: Value) -> PyResult<Value> {
    for index in [PROPERTY_GETTER_FIELD, FSET, FDEL] {
        if let Some(accessor) = field(this, index)
            && is_abstract(rt, accessor)?
        {
            return Ok(Value::TRUE);
        }
    }
    Ok(Value::FALSE)
}
