//! A JS class's instance prototype is a view of its Python type's instance members.
//! Keeping the actual members in the type's MRO lets normal descriptors, instance
//! storage, `super`, and version-guarded method lookups keep working.

use abi::Value;
use compiler::CodeFlags;
use gc::Tracer;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Gc, Name, PyResult, Rt, Slot, Type, TypeFlags, attribute, descr, instance, mro,
    native, slots, typeops,
};

use super::{
    JS_FUNCTION_PROTO_KEY, JS_OBJECT_PROTO_KEY, TypeKey, binds_receiver, ops_helpers, registered,
    state_rt, str_is, type_error,
};
use crate::function::Function;
use crate::state::VmThread;

static PROTOTYPE_TYPE: TypeKey = TypeKey::new("JsClassPrototype");
// Both dictionaries are lazy: neither normal class creation nor `C.prototype` reads need them.
const EDITED_KEYS: u32 = 0;
const SHADOWED_STATICS: u32 = 1;

struct Prototype(Value);

// SAFETY: the owner is the native payload's only reference and is immutable after allocation.
unsafe impl native::NativeObject for Prototype {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.0);
    }
}

fn owner(value: Value) -> Option<Gc<Type>> {
    Gc::<Type>::downcast(native::get::<Prototype>(&value)?.0)
}

fn is_class(ty: Gc<Type>) -> bool {
    !ty.js_prototype.get().is_unbound()
}

/// JS property operations on these receivers are not ordinary Python attribute operations.
pub fn uses_class_prototype_protocol(_rt: &Rt, value: Value) -> bool {
    Gc::<Type>::downcast(value).is_some_and(is_class) || owner(value).is_some()
}

/// An own static wrapper whose JS lookup delegates to Python without consulting a
/// side table. Hits must recheck the class version and the unmaterialized prototype:
/// a static assignment can install an override there without touching the MRO.
/// Restricting to own wrappers avoids a guard for every prototype in an inherited lookup.
pub fn class_method_wrapper(rt: &Rt, object: Value, name: Gc<Str>) -> Option<Value> {
    let class = Gc::<Type>::downcast(object)?;
    if class.ty() != rt.ty(BuiltinType::Type) || !class.js_prototype.get().is_none() || class.version.get() == 0
        || string::cached_hash(name).is_none() || str_is(name, "prototype")
        || mro::lookup(class.ty(), name).is_some()
    {
        return None;
    }
    let wrapper = mro::own_attribute(class, name)?;
    (rt.is_exact(wrapper, BuiltinType::ClassMethod) || rt.is_exact(wrapper, BuiltinType::StaticMethod))
        .then_some(wrapper)
}

pub(crate) fn mark_class(rt: &Rt, ty: Gc<Type>) {
    // A custom metaclass can return a class that already has its own prototype.
    if !is_class(ty) && ty.has_flags(TypeFlags::HEAP_TYPE) {
        ty.js_prototype.set(rt, ty, Value::NONE);
    }
}

pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    let base = vm.rt.ty(BuiltinType::Object);
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "JsClassPrototype",
            module: "js",
            doc: None,
            layout: native::layout(2),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: &[],
        },
        &[base],
    )?;
    vm.register_type(&PROTOTYPE_TYPE, ty);
    Ok(())
}

fn prototype(rt: &mut Rt, class: Gc<Type>) -> PyResult<Value> {
    let existing = class.js_prototype.get();
    if !existing.is_none() {
        return Ok(existing);
    }
    let ty = registered(rt, &PROTOTYPE_TYPE)?;
    let owner = class.value(rt);
    let value = native::alloc(rt, ty, Prototype(owner))?;
    class.js_prototype.set(rt, class, value);
    Ok(value)
}

fn first_base(class: Gc<Type>) -> Option<Gc<Type>> {
    let bases = Gc::<Tuple>::downcast(class.bases.get())?;
    if tuple::len(bases) == 0 {
        return None;
    }
    Gc::<Type>::downcast(tuple::item(bases, 0))
}

fn ordinary_metatype_get(rt: &Rt, class: Gc<Type>) -> bool {
    let meta = class.ty();
    meta.slot(Slot::GetAttribute) == rt.ty(BuiltinType::Type).slot(Slot::GetAttribute)
        && meta.slot(Slot::GetAttr).is_none()
}

fn ordinary_metatype_store(rt: &Rt, class: Gc<Type>, key: Gc<Str>, slot: Slot) -> bool {
    let meta = class.ty();
    meta.slot(slot) == rt.ty(BuiltinType::Type).slot(slot)
        && !mro::lookup_cached(rt, meta, key).is_some_and(|value| slots::is_data_descriptor(rt, value))
}

fn side_map(rt: &Rt, class: Gc<Type>, field: u32) -> Option<Gc<Dict>> {
    let proto = class.js_prototype.get();
    if !proto.is_obj() {
        return None;
    }
    Gc::<Dict>::exact(instance::field(rt, proto, field))
}

fn side_entry(rt: &Rt, class: Gc<Type>, field: u32, key: Gc<Str>) -> Option<Value> {
    dict::get_str(side_map(rt, class, field)?, key)
}

fn put_side(rt: &mut Rt, class: Gc<Type>, field: u32, key: Value, value: Value) -> PyResult<()> {
    let storage = match side_map(rt, class, field) {
        Some(storage) => storage,
        None => {
            let proto = prototype(rt, class)?;
            let storage = dict::new(rt)?;
            instance::set_field(rt, proto, field, storage);
            Gc::<Dict>::exact(storage).expect("fresh side dictionary")
        }
    };
    dict::setitem(rt, storage, key, value)
}

fn is_prototype_entry(rt: &Rt, class: Gc<Type>, key: Gc<Str>, value: Value) -> bool {
    if !is_class(class) {
        return false;
    }
    if let Some(edited) = side_entry(rt, class, EDITED_KEYS, key) {
        return edited == Value::TRUE;
    }
    implicit_prototype_entry(rt, key, value)
}

fn implicit_prototype_entry(rt: &Rt, key: Gc<Str>, value: Value) -> bool {
    // Initial class methods live directly in the namespace; static methods have
    // a classmethod/staticmethod wrapper. __init__ is internal to the Python bridge.
    !str_is(key, "__init__")
        && (Gc::<Function>::exact(value).is_some_and(|f| f.code().has_flags(CodeFlags::JS))
            || rt.is_exact(value, BuiltinType::Property))
}

fn private_key(key: Gc<Str>) -> bool {
    string::code_points(key).next() == Some(u32::from(b'#'))
}

fn own_prototype_entry(rt: &Rt, class: Gc<Type>, key: Gc<Str>) -> Option<Value> {
    if let Some(value) = mro::own_attribute(class, key)
        && is_prototype_entry(rt, class, key, value)
    {
        return Some(value);
    }
    (str_is(key, "constructor") && side_entry(rt, class, EDITED_KEYS, key) != Some(Value::FALSE))
        .then(|| class.value(rt))
}

fn prototype_entry(rt: &Rt, class: Gc<Type>, key: Gc<Str>) -> Option<Value> {
    if private_key(key) {
        return None;
    }
    mro::mro_types(class).filter(|&ty| is_class(ty)).find_map(|ty| own_prototype_entry(rt, ty, key))
}

/// On an otherwise missing instance property, supply the prototype's default constructor
/// backlink without putting a synthetic Python attribute in every class namespace.
pub(super) fn default_instance_constructor(rt: &Rt, obj: Value, key: Gc<Str>) -> Option<Value> {
    if !str_is(key, "constructor") {
        return None;
    }
    let class = rt.type_of(obj);
    if !is_class(class) {
        return super::type_rt(rt, &super::JS_ERROR_TYPE)
            .filter(|&error| mro::is_subtype(class, error))
            .map(|_| class.value(rt));
    }
    if !attribute::uses_generic_getattribute(rt, class)
        || class.slot(Slot::GetAttr).is_some()
    {
        return None;
    }
    string::hash(rt, key);
    for base in mro::mro_types(class).filter(|&ty| is_class(ty)) {
        if side_entry(rt, base, EDITED_KEYS, key) != Some(Value::FALSE) {
            // An explicit instance property has already gone through the attribute protocol.
            return mro::own_attribute(base, key).is_none().then(|| base.value(rt));
        }
    }
    None
}

fn is_reserved_prototype(rt: &Rt, class: Gc<Type>, key: Gc<Str>) -> bool {
    str_is(key, "prototype")
        && mro::lookup_cached(rt, class.ty(), key).is_none()
        && !mro::own_attribute(class, key).is_some_and(|value| !is_prototype_entry(rt, class, key, value))
}

/// Outer `None` delegates to Python. `Some(None)` is a JS static-property miss.
pub(super) fn get_property(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Option<Option<Value>>> {
    property(rt, obj, key, true)
}

pub(super) fn has_property(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Option<bool>> {
    property(rt, obj, key, false).map(|found| found.map(|entry| entry.is_some()))
}

fn property(rt: &mut Rt, obj: Value, key: Value, read: bool) -> PyResult<Option<Option<Value>>> {
    let Some(text) = Gc::<Str>::exact(key) else { return Ok(None) };
    if let Some(class) = owner(obj) {
        string::hash(rt, text);
        let found = lookup(rt, class, obj, key, text, read)?;
        return Ok(Some(if read { Some(found.unwrap_or(Value::UNDEFINED)) } else { found }));
    }
    let Some(class) = Gc::<Type>::downcast(obj).filter(|&ty| is_class(ty)) else {
        return Ok(None);
    };
    if !ordinary_metatype_get(rt, class) {
        return Ok(None);
    }
    string::hash(rt, text);
    if is_reserved_prototype(rt, class, text) {
        return if read {
            prototype(rt, class).map(|value| Some(Some(value)))
        } else {
            Ok(Some(Some(Value::TRUE)))
        };
    }
    let meta = mro::lookup_cached(rt, class.ty(), text);
    if meta.is_some_and(|value| slots::is_data_descriptor(rt, value)) {
        return Ok(None);
    }
    // Skip instance members when resolving a constructor property. In particular a
    // derived prototype method must not mask an inherited static method.
    let mut skipped_instance_member = false;
    for base in mro::mro_types(class) {
        if let Some(value) = side_entry(rt, base, SHADOWED_STATICS, text) {
            return read_static(rt, obj, value, read);
        }
        if let Some(value) = mro::own_attribute(base, text) {
            if is_prototype_entry(rt, base, text, value) {
                skipped_instance_member = true;
            } else if skipped_instance_member || !read {
                return read_static(rt, obj, value, read);
            } else {
                return Ok(None); // The ordinary Python descriptor path is correct.
            }
        }
    }
    if let Some(meta) = meta {
        if !read {
            return Ok(Some(Some(meta)));
        }
        if !skipped_instance_member {
            return Ok(None);
        }
        if slots::is_descriptor(rt, meta) {
            let metatype = class.ty().value(rt);
            return descriptor_result(rt, meta, Some(obj), metatype).map(Some);
        }
        return Ok(Some(Some(meta)));
    }
    Ok(Some(None))
}

fn read_static(rt: &mut Rt, class: Value, value: Value, read: bool) -> PyResult<Option<Option<Value>>> {
    if read && slots::is_descriptor(rt, value) {
        descriptor_result(rt, value, None, class).map(Some)
    } else {
        Ok(Some(Some(value)))
    }
}

fn descriptor_result(rt: &mut Rt, descriptor: Value, receiver: Option<Value>, class: Value) -> PyResult<Option<Value>> {
    match slots::descr_get(rt, descriptor, receiver, class) {
        Ok(value) => Ok(Some(value)),
        Err(_) if rt.catch(objects::Exc::AttributeError) => Ok(None),
        Err(raised) => Err(raised),
    }
}

fn lookup(rt: &mut Rt, class: Gc<Type>, receiver: Value, key: Value, text: Gc<Str>, read: bool) -> PyResult<Option<Value>> {
    if let Some(value) = prototype_entry(rt, class, text) {
        if read && !value.is_func() && slots::is_descriptor(rt, value) {
            let instance = (!rt.is_exact(value, BuiltinType::StaticMethod)).then_some(receiver);
            let class = class.value(rt);
            return descriptor_result(rt, value, instance, class);
        }
        return Ok(Some(value));
    }
    let object_proto = state_rt(rt, &JS_OBJECT_PROTO_KEY);
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, key);
        ops_helpers::lookup_chain(rt, object_proto, receiver, key, read)
    })
}

/// Lookup when a class prototype occurs inside another object's prototype chain.
pub(super) fn lookup_chain(rt: &mut Rt, proto: Value, receiver: Value, key: Value, read: bool) -> PyResult<Option<Option<Value>>> {
    let Some(class) = owner(proto) else { return Ok(None) };
    let Some(text) = Gc::<Str>::exact(key) else { return Ok(Some(None)) };
    string::hash(rt, text);
    lookup(rt, class, receiver, key, text, read).map(Some)
}

pub(super) fn set_property(rt: &mut Rt, obj: Value, key: Value, value: Value) -> PyResult<bool> {
    let Some(text) = Gc::<Str>::exact(key) else { return Ok(false) };
    if let Some(class) = owner(obj) {
        if private_key(text) {
            return Err(type_error(rt, "Cannot modify a private class member through its prototype"));
        }
        string::hash(rt, text);
        let ctor = class.value(rt);
        return abi::rooted(rt, 3, |rt, roots| {
            roots.set(0, obj);
            roots.set(1, key);
            roots.set(2, value);
            if !ordinary_metatype_store(rt, class, text, Slot::SetAttr) {
                attribute::setattr(rt, ctor, key, value)?;
                return Ok(true);
            }
            if let Some(descriptor) = prototype_entry(rt, class, text)
                && slots::is_data_descriptor(rt, descriptor)
            {
                slots::descr_set(rt, descriptor, obj, Some(value))?;
                return Ok(true);
            }
            // Bare Python functions always bind through the Type's MRO. A JS function
            // with no `this` needs a receiverless descriptor instead; this internal
            // wrapper needs no copied callable metadata or guest attribute lookups.
            let value = if Gc::<Function>::exact(value).is_some_and(|f| f.code().has_flags(CodeFlags::JS))
                && !binds_receiver(value)
            {
                let ty = rt.ty(BuiltinType::StaticMethod);
                let wrapper = instance::new(rt, ty)?;
                instance::set_field(rt, wrapper, descr::WRAPPED_CALLABLE_FIELD, value);
                wrapper
            } else {
                value
            };
            roots.set(2, value);
            if let Some(old) = mro::own_attribute(class, text)
                && !is_prototype_entry(rt, class, text, old)
                && side_entry(rt, class, SHADOWED_STATICS, text).is_none()
            {
                put_side(rt, class, SHADOWED_STATICS, key, old)?;
            }
            let edited = side_entry(rt, class, EDITED_KEYS, text);
            if edited == Some(Value::FALSE)
                || (edited.is_none() && !implicit_prototype_entry(rt, text, value))
            {
                put_side(rt, class, EDITED_KEYS, key, Value::TRUE)?;
            }
            attribute::setattr(rt, ctor, key, value)?;
            Ok(true)
        });
    }
    let Some(class) = Gc::<Type>::downcast(obj).filter(|&ty| is_class(ty)) else {
        return Ok(false);
    };
    string::hash(rt, text);
    if !ordinary_metatype_store(rt, class, text, Slot::SetAttr) {
        return Ok(false);
    }
    if is_reserved_prototype(rt, class, text) {
        return Err(type_error(rt, "Cannot assign to read only property 'prototype'"));
    }
    if prototype_entry(rt, class, text).is_some()
        || mro::own_attribute(class, text).is_some_and(|old| is_prototype_entry(rt, class, text, old))
        || side_entry(rt, class, SHADOWED_STATICS, text).is_some()
        || Gc::<Function>::exact(value).is_some_and(|f| f.code().has_flags(CodeFlags::JS))
    {
        abi::rooted(rt, 3, |rt, roots| {
            roots.set(0, obj);
            roots.set(1, key);
            roots.set(2, value);
            put_side(rt, class, SHADOWED_STATICS, key, value)
        })?;
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn delete_property(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Option<bool>> {
    let Some(class) = owner(obj).or_else(|| Gc::<Type>::downcast(obj).filter(|&ty| is_class(ty))) else {
        return Ok(None);
    };
    let Some(text) = Gc::<Str>::exact(key) else { return Ok(None) };
    if owner(obj).is_some() && private_key(text) {
        return Ok(Some(true));
    }
    string::hash(rt, text);
    if !ordinary_metatype_store(rt, class, text, Slot::DelAttr) {
        if owner(obj).is_some() {
            let ctor = class.value(rt);
            return abi::rooted(rt, 1, |rt, roots| {
                roots.set(0, key);
                attribute::delattr(rt, ctor, key)?;
                Ok(Some(true))
            });
        }
        return Ok(None);
    }
    if owner(obj).is_none() {
        if is_reserved_prototype(rt, class, text) {
            return Err(type_error(rt, "Cannot delete property 'prototype'"));
        }
        return abi::rooted(rt, 2, |rt, roots| {
            roots.set(0, obj);
            roots.set(1, key);
            if mro::own_attribute(class, text).is_some_and(|value| !is_prototype_entry(rt, class, text, value)) {
                attribute::delattr(rt, obj, key)?;
            }
            if let Some(storage) = side_map(rt, class, SHADOWED_STATICS)
                && dict::get_str(storage, text).is_some()
            {
                dict::delitem(rt, storage, key)?;
            }
            Ok(Some(true))
        });
    }
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, obj);
        roots.set(1, key);
        if mro::own_attribute(class, text).is_some_and(|value| is_prototype_entry(rt, class, text, value)) {
            let ctor = class.value(rt);
            attribute::delattr(rt, ctor, key)?;
        }
        if str_is(text, "constructor") {
            put_side(rt, class, EDITED_KEYS, key, Value::FALSE)?;
        } else if let Some(storage) = side_map(rt, class, EDITED_KEYS)
            && dict::get_str(storage, text).is_some()
        {
            dict::delitem(rt, storage, key)?;
        }
        Ok(Some(true))
    })
}

/// `[[GetOwnProperty]]` of a class prototype view (its methods, accessors and
/// `constructor`) or of a class's reserved `prototype`. Outer `None` when `obj` is neither
/// (or the key is a class's other own member, left to the ordinary reflection).
pub(super) fn own_property(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Option<Option<super::properties::Property>>> {
    use super::properties::Property;
    let Some(text) = Gc::<Str>::exact(key) else {
        return Ok(owner(obj).map(|_| None));
    };
    if let Some(class) = owner(obj) {
        if private_key(text) {
            return Ok(Some(None));
        }
        string::hash(rt, text);
        let Some(value) = own_prototype_entry(rt, class, text) else { return Ok(Some(None)) };
        if !rt.is_exact(value, BuiltinType::Property) {
            return Ok(Some(Some(Property::data(value, true, false, true))));
        }
        return abi::rooted(rt, 2, |rt, roots| {
            let half = |rt: &mut Rt, field: &'static str| -> PyResult<Value> {
                let field = super::name(rt, field)?;
                let function = attribute::getattr(rt, value, field)?;
                Ok(if function.is_none() { Value::UNDEFINED } else { function })
            };
            roots.set(0, half(rt, "fget")?);
            roots.set(1, half(rt, "fset")?);
            Ok(Some(Some(Property::accessor_pair(roots[0], roots[1], false, true))))
        });
    }
    if let Some(class) = Gc::<Type>::downcast(obj).filter(|&ty| is_class(ty) && ordinary_metatype_get(rt, ty)) {
        string::hash(rt, text);
        if is_reserved_prototype(rt, class, text) {
            let proto = prototype(rt, class)?;
            return Ok(Some(Some(Property::data(proto, false, false, false))));
        }
    }
    Ok(None)
}

pub(super) fn get_prototype_of(rt: &mut Rt, obj: Value) -> PyResult<Option<Value>> {
    if let Some(class) = owner(obj) {
        let parent = first_base(class).filter(|&ty| is_class(ty));
        return match parent {
            Some(parent) => prototype(rt, parent).map(Some),
            None => Ok(Some(state_rt(rt, &JS_OBJECT_PROTO_KEY))),
        };
    }
    if let Some(class) = Gc::<Type>::downcast(obj).filter(|&ty| is_class(ty) && ordinary_metatype_get(rt, ty)) {
        let parent = first_base(class).filter(|&ty| ty != rt.ty(BuiltinType::Object));
        return Ok(Some(parent.map_or_else(|| state_rt(rt, &JS_FUNCTION_PROTO_KEY), |ty| ty.value(rt))));
    }
    let class = rt.type_of(obj);
    if is_class(class) && ordinary_metatype_get(rt, class) {
        let key = Gc::<Str>::exact(rt.name(Name::Prototype)).expect("interned prototype name");
        if is_reserved_prototype(rt, class, key) {
            return prototype(rt, class).map(Some);
        }
    }
    Ok(None)
}
