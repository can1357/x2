//! `super(type, obj)` and the unbound `super(type)`: attribute lookup that starts after
//! `type` in the MRO of `obj`'s class. The compiler turns the zero-argument form into the
//! two-argument one; without that, `super()` raises `RuntimeError`.
//!
//! Fields: `__thisclass__`, `__self__` (unset for the unbound form) and `__self_class__`.

use abi::Value;

use crate::attrs;
use crate::call::call;
use crate::error::{Exc, PyResult};
use crate::layout::{Fields, Gc};
use crate::mro;
use crate::names::Name;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::slots;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{MethodDef, NativeFn, Type, TypeFlags};
use crate::typeops::{Text, attribute_key, keyword_count};
use crate::{attribute, instance};

use super::{get_arguments, instance_of};

/// Number of fields of a `super` object.
pub(super) const FIELDS: u16 = 3;
/// Field holding `__thisclass__`.
const THIS_CLASS: usize = 0;
/// Field holding `__self__`.
const SELF: usize = 1;
/// Field holding `__self_class__`.
const SELF_CLASS: usize = 2;

/// The namespace of `super`.
pub(super) static SUPER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(super_new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__init__", NativeFn::Keywords(super_init))
        .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
    MethodDef::method("__getattribute__", NativeFn::OneArg(super_getattribute))
        .with_doc("Return getattr(self, name)."),
    MethodDef::method(
        "__get__",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: super_get,
        },
    )
    .with_doc("Return an attribute of instance, which is of type owner."),
    MethodDef::method("__repr__", NativeFn::NoArgs(super_repr)).with_doc("Return repr(self)."),
    MethodDef::getter("__thisclass__", super_this_class)
        .as_member()
        .with_doc("the class invoking super()"),
    MethodDef::getter("__self__", super_self)
        .as_member()
        .with_doc("the instance invoking super(); may be None"),
    MethodDef::getter("__self_class__", super_self_class)
        .as_member()
        .with_doc("the type of the instance invoking super(); may be None"),
];

/// The fields of the `super` object a method receives.
fn fields(this: Value) -> Fields {
    instance_of(this).fields()
}

/// A field, `None` while unset.
fn field(this: Value, index: usize) -> Option<Value> {
    let value = fields(this).get(index);
    (!value.is_unbound()).then_some(value)
}

/// `super.__new__(cls, …)`: an empty `super` of `cls`.
fn super_new(rt: &mut Rt, cls: Value, _args: &[Value], _kwnames: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(cls).expect("the descriptor passes a class");
    instance::new(rt, class)
}

/// The class `super(type, obj)` searches the MRO of (CPython's `supercheck`): `obj` itself
/// for a subclass of `type`, else `type(obj)` or `obj.__class__` when it derives from `type`.
fn super_check(rt: &mut Rt, this_class: Gc<Type>, obj: Value) -> PyResult<Gc<Type>> {
    if let Some(class) = Gc::<Type>::downcast(obj)
        && mro::is_subtype(class, this_class)
    {
        return Ok(class);
    }
    let obj_type = rt.type_of(obj);
    if mro::is_subtype(obj_type, this_class) {
        return Ok(obj_type);
    }
    let class_name = rt.name(Name::Class);
    if let Some(declared) = attribute::getattr_opt(rt, obj, class_name)?
        && let Some(declared) = Gc::<Type>::downcast(declared)
        && declared != obj_type
        && mro::is_subtype(declared, this_class)
    {
        return Ok(declared);
    }
    let (kind, name) = match Gc::<Type>::downcast(obj) {
        Some(class) => ("type", class.display_name()),
        None => ("instance of", obj_type.display_name()),
    };
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "super(type, obj): obj ({kind} {name}) is not an instance or subtype of type ({}).",
            this_class.display_name()
        ),
    ))
}

/// `super.__init__(type, obj=None)`.
fn super_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    if keyword_count(kwnames) != 0 {
        return Err(rt.raise(Exc::TypeError, "super() takes no keyword arguments"));
    }
    if args.len() > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("super() expected at most 2 arguments, got {}", args.len()),
        ));
    }
    let Some(&first) = args.first() else {
        return Err(rt.raise(Exc::RuntimeError, "super(): no arguments"));
    };
    let Some(this_class) = Gc::<Type>::downcast(first) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "super() argument 1 must be a type, not {}",
                rt.type_name(first)
            ),
        ));
    };
    let obj = args.get(1).copied().filter(|obj| !obj.is_none());
    let obj_type = match obj {
        Some(obj) => Some(super_check(rt, this_class, obj)?),
        None => None,
    };
    let storage = fields(this);
    storage.set(rt, THIS_CLASS, first);
    storage.set(rt, SELF, obj.unwrap_or(Value::UNBOUND));
    let obj_type = obj_type.map_or(Value::UNBOUND, |class| class.value(rt));
    storage.set(rt, SELF_CLASS, obj_type);
    Ok(Value::NONE)
}

/// The class attribute `name` found after `this_class` in `obj_type`'s MRO (CPython's
/// `_super_lookup_descr`). When that is the class's own MRO and its tail is exactly its
/// sole base's MRO (single inheritance), the base's cached lookup answers.
fn lookup_after(rt: &Rt, this_class: Gc<Type>, obj_type: Gc<Type>, name: Gc<Str>) -> Option<Value> {
    if obj_type == this_class
        && let Some(base) = sole_base_tail(rt, this_class)
    {
        return mro::lookup_cached(rt, base, name);
    }
    let mut classes = mro::mro_types(obj_type).skip_while(|&class| class != this_class);
    classes.next()?;
    classes.find_map(|class| mro::own_attribute(class, name))
}

/// The sole base of `class` when `class`'s `__mro__` is that base's `__mro__` after
/// `class` itself.
fn sole_base_tail(rt: &Rt, class: Gc<Type>) -> Option<Gc<Type>> {
    let bases = Gc::<Tuple>::downcast(class.bases.get())?;
    if tuple::len(bases) != 1 {
        return None;
    }
    let base = Gc::<Type>::downcast(tuple::item(bases, 0))?;
    let own = Gc::<Tuple>::downcast(class.mro.get())?;
    let inherited = Gc::<Tuple>::downcast(base.mro.get())?;
    let own = tuple::as_slice(&own);
    (own.first() == Some(&class.value(rt)) && own[1..] == *tuple::as_slice(&inherited)).then_some(base)
}

/// Looks up `name` as `super(this_class, obj).name` does, without the `super` object.
///
/// CPython's `_PySuper_Lookup`, for `LOAD_SUPER_ATTR` and `LOAD_SUPER_METHOD`: `obj` is
/// checked as `super(this_class, obj)` checks it (the same `TypeError`; `None` is checked
/// like any object), then `name` is looked up in the classes after `this_class` in the MRO of
/// the class that check selects. With `method`, a method descriptor (a plain function) found
/// for an instance comes back unbound with `obj` as the second item, the F6 method pair;
/// anything else is bound through `__get__` (to `obj`, or to nothing when `obj` is the class
/// itself) and comes back with `Value::NO_SELF`. A JavaScript native that takes the receiver
/// first ([`MethodDef::js_receiver`](crate::MethodDef::js_receiver), the `__init__` of an
/// open class) pairs with `obj` the same way. A name no later class defines is looked up on
/// a real `super` object: its own attributes, else `AttributeError`.
pub fn super_lookup(
    rt: &mut Rt,
    this_class: Gc<Type>,
    obj: Value,
    name: Gc<Str>,
    method: bool,
) -> PyResult<(Value, Value)> {
    let obj_type = super_check(rt, this_class, obj)?;
    let owner = obj_type.value(rt);
    if let Some(found) = lookup_after(rt, this_class, obj_type, name) {
        let instance = (obj != owner).then_some(obj);
        let takes_this = super::native_def(found).is_some_and(|def| def.js_receiver);
        if method && instance.is_some() && (takes_this || rt.has_type_flags(found, TypeFlags::METHOD_DESCRIPTOR)) {
            return Ok((found, obj));
        }
        if takes_this && let Some(instance) = instance {
            return super::new_bound_method(rt, found, instance).map(|bound| (bound, Value::NO_SELF));
        }
        if !slots::is_descriptor(rt, found) {
            return Ok((found, Value::NO_SELF));
        }
        return slots::descr_get(rt, found, instance, owner).map(|value| (value, Value::NO_SELF));
    }
    let class = rt.ty(BuiltinType::Super).value(rt);
    let this_class = this_class.value(rt);
    let proxy = call(rt, class, &[this_class, obj], Value::NONE)?;
    let name = name.value(rt);
    attribute::getattr(rt, proxy, name).map(|value| (value, Value::NO_SELF))
}

/// `super.__getattribute__(name)`: the attribute from the classes after `__thisclass__`,
/// bound to `__self__` (or to the class for a class-level super), else the attributes of
/// the `super` object itself; `__class__` is always the latter.
fn super_getattribute(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let key = attribute_key(rt, name)?;
    let class_name = Gc::<Str>::downcast(rt.name(Name::Class));
    let is_class_attribute = class_name.is_some_and(|class_name| string::eq(key, class_name));
    if let (Some(this_class), Some(obj_type)) = (field(this, THIS_CLASS), field(this, SELF_CLASS))
        && !is_class_attribute
        && let (Some(this_class), Some(obj_type)) = (
            Gc::<Type>::downcast(this_class),
            Gc::<Type>::downcast(obj_type),
        )
        && let Some(found) = lookup_after(rt, this_class, obj_type, key)
    {
        let owner = obj_type.value(rt);
        let instance = field(this, SELF).filter(|&obj| obj != owner);
        if let Some(instance) = instance
            && super::native_def(found).is_some_and(|def| def.js_receiver)
        {
            return super::new_bound_method(rt, found, instance);
        }
        if !slots::is_descriptor(rt, found) {
            return Ok(found);
        }
        return slots::descr_get(rt, found, instance, owner);
    }
    if let Some(value) = attrs::generic_getattr(rt, this, name)? {
        Ok(value)
    } else {
        let message = format!(
            "'{}' object has no attribute '{}'",
            rt.type_name(this),
            Text(name)
        );
        Err(attrs::attribute_error(rt, this, name, message))
    }
}

/// `super.__get__(instance, owner)`: an unbound super bound to `instance`; anything else is
/// returned as is.
fn super_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (instance, owner) = get_arguments(rt, args)?;
    super_get_core(rt, this, instance, owner)
}

/// The descriptor-protocol core of [`super_get`]: `instance` is absent for access on the class.
pub(super) fn super_get_core(
    rt: &mut Rt,
    this: Value,
    instance: Option<Value>,
    _: Option<Value>,
) -> PyResult<Value> {
    let Some(instance) = instance.filter(|value| !value.is_none()) else {
        return Ok(this);
    };
    if field(this, SELF).is_some() {
        return Ok(this);
    }
    let this_class = field(this, THIS_CLASS).unwrap_or(Value::NONE);
    let class = if rt.is_exact(this, BuiltinType::Super) {
        rt.ty(BuiltinType::Super).value(rt)
    } else {
        rt.type_of(this).value(rt)
    };
    call(rt, class, &[this_class, instance], Value::NONE)
}

/// `<super: <class 'T'>, <X object>>` or `<super: <class 'T'>, NULL>` (CPython shows the
/// classes' `__name__`, without module).
fn super_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = |value: Option<Value>| {
        value.and_then(Gc::<Type>::downcast).map_or_else(
            || "NULL".to_owned(),
            |class| class.display_name().to_string(),
        )
    };
    let this_class = name(field(this, THIS_CLASS));
    let text = match field(this, SELF_CLASS) {
        Some(obj_type) => format!(
            "<super: <class '{this_class}'>, <{} object>>",
            name(Some(obj_type))
        ),
        None => format!("<super: <class '{this_class}'>, NULL>"),
    };
    string::from_str(rt, &text)
}

/// `__thisclass__`.
fn super_this_class(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(this, THIS_CLASS).unwrap_or(Value::NONE))
}

/// `__self__`.
fn super_self(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(this, SELF).unwrap_or(Value::NONE))
}

/// `__self_class__`.
fn super_self_class(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(this, SELF_CLASS).unwrap_or(Value::NONE))
}
