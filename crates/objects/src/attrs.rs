//! Implements instance attribute access and storage.
//!
//! The attribute protocol of instances: `object.__getattribute__`, `object.__setattr__` and
//! `object.__delattr__` ([`generic_getattr`], [`generic_setattr`]), and every access to an
//! instance's own storage: its `__dict__` ([`instance_dict`], the `__dict__` attribute) and
//! its `__slots__` members ([`member_value`], [`set_member`]).
//!
//! All instance storage is reached through this module. Instances of ordinary
//! classes keep their attributes as inline values indexed by the class's shared keys, falling
//! back to a real dict ("materialising" it) when `__dict__` is taken or the instance diverges
//! from the class's key order (objects-api §15.1). This module also answers the interpreter's
//! cache probes ([`probe_load`], [`probe_store`], [`probe_method`], §15.3).
//!
//! **Precedence** (CPython's `_PyObject_GenericGetAttrWithDict`): a data descriptor found on
//! the type wins; then the instance dict; then a non-data descriptor (bound with `__get__`) or
//! a plain class attribute. A miss is `Ok(None)` with no exception built, so the caller can
//! try `__getattr__` cheaply.

use core::hint::cold_path;

use abi::{ObjKind, Value};

use crate::cobject::CObject;
use crate::descr;
use crate::dict::{self, Dict};
use crate::error::{Exc, PyResult, Raised};
use crate::instance::{self, Instance};
use crate::layout::{Fields, Gc};
use crate::mro;
use crate::names::Slot;
use crate::registry::BuiltinType;
use crate::runtime::{CapiHooks, Rt};
use crate::slots::{self, Change};
use crate::string::{self, Str};
use crate::typeobj::{Type, TypeFlags};
use crate::typeops::{self, Text, attribute_key};
use crate::{attribute, intern, weakref};

/// `object.__getattribute__(obj, name)`: `Ok(None)` for a plain miss (no exception).
/// `name` must be a `str`.
pub fn generic_getattr(rt: &mut Rt, obj: Value, name: Value) -> PyResult<Option<Value>> {
    let key = attribute_key(rt, name)?;
    let ty = rt.type_of(obj);
    let found = mro::lookup_cached(rt, ty, key);
    let has_get = found.is_some_and(|descriptor| slots::is_descriptor(rt, descriptor));
    if let Some(descriptor) = found
        && has_get
        && slots::is_data_descriptor(rt, descriptor)
    {
        let owner = ty.value(rt);
        return slots::descr_get(rt, descriptor, Some(obj), owner).map(Some);
    }
    if let Some(instance) = instance::inline_instance(obj) {
        if let Some(index) = key_index(ty, key)
            && index < instance.used()
        {
            let value = instance.slot(index);
            if !value.is_unbound() {
                return Ok(Some(value));
            }
        }
    } else if let Some(namespace) = existing_dict(rt, obj)
        && let Some(value) = dict::lookup(rt, namespace, name)?
    {
        return Ok(Some(value));
    }
    match found {
        Some(descriptor) if has_get => {
            let owner = ty.value(rt);
            slots::descr_get(rt, descriptor, Some(obj), owner).map(Some)
        }
        found => Ok(found),
    }
}

/// Sets or deletes an object attribute.
///
/// `object.__setattr__(obj, name, value)` (`Some`) and `object.__delattr__(obj, name)`
/// (`None`): a data descriptor on the type handles it; otherwise the instance dict changes.
/// On a class (only reachable when called directly) the class's own `type.__setattr__`
/// runs, so the type's caches stay consistent.
pub fn generic_setattr(rt: &mut Rt, obj: Value, name: Value, value: Option<Value>) -> PyResult<()> {
    let key = attribute_key(rt, name)?;
    if let Some(class) = Gc::<Type>::downcast(obj) {
        return typeops::type_setattr(rt, class, name, value);
    }
    let ty = rt.type_of(obj);
    let found = mro::lookup_cached(rt, ty, key);
    if let Some(descriptor) = found
        && slots::is_data_descriptor(rt, descriptor)
    {
        return slots::descr_set(rt, descriptor, obj, value);
    }
    if !ty.layout().has_dict() && !has_c_dict(rt, obj) {
        cold_path();
        let message = match found {
            Some(_) => format!(
                "'{}' object attribute '{}' is read-only",
                ty.display_name(),
                Text(name)
            ),
            None if ty.has_flags(TypeFlags::CUSTOM_SETATTR) => {
                format!(
                    "'{}' object has no attribute '{}'",
                    ty.display_name(),
                    Text(name)
                )
            }
            None => format!(
                "'{}' object has no attribute '{}' and no __dict__ for setting new attributes",
                ty.display_name(),
                Text(name)
            ),
        };
        return Err(attribute_error(rt, obj, name, message));
    }
    if let Some(instance) = instance::inline_instance(obj)
        && store_inline(rt, ty, instance, name, value)?
    {
        return Ok(());
    }
    if let Some(value) = value {
        let namespace = instance_dict(rt, obj)?.expect("the type has a dict field");
        dict::setitem(rt, namespace, name, value)
    } else {
        let deleted = match existing_dict(rt, obj) {
            Some(namespace) => dict::delitem(rt, namespace, name),
            None => Err(rt.raise(Exc::KeyError, name)),
        };
        match deleted {
            Err(_) if rt.catch(Exc::KeyError) => {
                let message = format!(
                    "'{}' object has no attribute '{}'",
                    ty.display_name(),
                    Text(name)
                );
                Err(attribute_error(rt, obj, name, message))
            }
            other => other,
        }
    }
}

/// Raises `AttributeError(message)` with its `name` and `obj` attributes set, as CPython's
/// `set_attribute_error_context` does; a failure to set them replaces the exception.
pub fn attribute_error(rt: &mut Rt, obj: Value, name: Value, message: String) -> Raised {
    let _ = rt.raise(Exc::AttributeError, message);
    let exc = rt.take_exception();
    let context = (|| -> PyResult<()> {
        let name_key = intern::intern_static(rt, "name")?;
        attribute::setattr(rt, exc, name_key, name)?;
        let obj_key = intern::intern_static(rt, "obj")?;
        attribute::setattr(rt, exc, obj_key, obj)
    })();
    match context {
        Ok(()) => rt.raise_value(exc),
        Err(raised) => raised,
    }
}

/// The instance dict of `obj` if it exists already: the namespace of a class, or the dict
/// field of an instance once something created or materialised it.
///
/// An instance whose attributes are still inline values has none (use [`instance_dict`] or [`state_dict`]).
/// Never allocates or runs Python.
#[inline(always)]
pub fn existing_dict(rt: &Rt, obj: Value) -> Option<Gc<Dict>> {
    let ty = rt.type_of(obj);
    let layout = ty.layout();
    if layout.kind == Some(ObjKind::Type) {
        return Gc::<Type>::downcast(obj).and_then(|class| Gc::<Dict>::downcast(class.dict.get()));
    }
    if layout.kind == Some(ObjKind::CObject)
        && let Some((hooks, object)) = c_object(rt, obj)
        && let Some(found) = (hooks.c_dict_get)(rt, object)
    {
        return found;
    }
    if !layout.has_dict() {
        return None;
    }
    Gc::<Dict>::downcast(instance::field(rt, obj, u32::from(layout.dict_field)))
}

/// The `__dict__` of `obj`, created on first use; `None` when its type gives instances no
/// dict field.
pub fn instance_dict(rt: &mut Rt, obj: Value) -> PyResult<Option<Gc<Dict>>> {
    if let Some(instance) = instance::inline_instance(obj) {
        return materialize(rt, instance).map(Some);
    }
    if let Some((hooks, object)) = c_object(rt, obj)
        && let Some(made) = (hooks.c_dict_make)(rt, object)?
    {
        return Ok(Some(made));
    }
    if let Some(existing) = existing_dict(rt, obj) {
        return Ok(Some(existing));
    }
    let layout = rt.type_of(obj).layout();
    if !layout.has_dict() {
        return Ok(None);
    }
    if instance::has_inline_dict(layout) {
        let Some(instance) = Gc::<Instance>::downcast(obj) else {
            return Ok(None);
        };
        let created = dict::new(rt)?;
        instance.set_inline_dict(rt, created);
        return Ok(Gc::<Dict>::downcast(created));
    }
    let Some(fields) = rt.fields(obj) else {
        return Ok(None);
    };
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, obj);
        let created = dict::new(rt)?;
        let index = usize::from(layout.dict_field);
        // Allocation observers can ask for this same dictionary and even populate it.
        // The receiver is pinned; its trailing fields never move.
        if let Some(existing) = Gc::<Dict>::downcast(fields.get(index)) {
            return Ok(Some(existing));
        }
        fields.set(rt, index, created);
        Ok(Gc::<Dict>::downcast(created))
    })
}

/// The C API hooks and the companion of an extension instance (`ObjKind::CObject`) when
/// the C API is bound; `None` otherwise.
#[inline]
fn c_object(rt: &Rt, obj: Value) -> Option<(&'static CapiHooks, Gc<CObject>)> {
    let object = Gc::<CObject>::downcast(obj)?;
    Some((rt.capi_hooks()?, object))
}

/// Whether `obj` is an extension instance whose type keeps its instance dict in a C slot.
fn has_c_dict(rt: &Rt, obj: Value) -> bool {
    c_object(rt, obj).is_some_and(|(hooks, object)| (hooks.c_dict_get)(rt, object).is_some())
}

/// The `__dict__` attribute of instances (getter).
pub fn dict_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    match instance_dict(rt, this)? {
        Some(namespace) => Ok(namespace.value(rt)),
        None => Err(rt.raise(Exc::AttributeError, "This object has no __dict__")),
    }
}

/// The `__dict__` attribute of instances (setter): a dict, or a dict subclass, replaces the
/// instance dict; deleting it leaves an empty one to be created on next use.
pub fn dict_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    if let Some((hooks, object)) = c_object(rt, this)
        && (hooks.c_dict_get)(rt, object).is_some()
    {
        if let Some(value) = value
            && !rt.has_type_flags(value, TypeFlags::DICT_SUBCLASS)
        {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "__dict__ must be set to a dictionary, not a '{}'",
                    rt.type_name(value)
                ),
            ));
        }
        if (hooks.set_c_dict)(rt, object, value)? {
            return Ok(());
        }
    }
    let layout = rt.type_of(this).layout();
    if !layout.has_dict() {
        return Err(rt.raise(Exc::AttributeError, "This object has no __dict__"));
    }
    let inline_dict = instance::has_inline_dict(layout);
    let fields = if inline_dict {
        None
    } else {
        let Some(fields) = rt.fields(this) else {
            return Err(rt.raise(Exc::AttributeError, "This object has no __dict__"));
        };
        Some(fields)
    };
    let new = match value {
        Some(value) if rt.has_type_flags(value, TypeFlags::DICT_SUBCLASS) => value,
        Some(value) => {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "__dict__ must be set to a dictionary, not a '{}'",
                    rt.type_name(value)
                ),
            ));
        }
        None => Value::UNBOUND,
    };
    if let Some(fields) = fields {
        if let Some(instance) = instance::inline_instance(this) {
            instance.retire_inline();
        }
        let current = fields.get(usize::from(layout.dict_field));
        if new != current
            && let Some(incoming) = Gc::<Dict>::downcast(new)
        {
            // A different dict becomes the instance's storage: caches keyed on the old one's
            // keys version must not match it (§15).
            dict::invalidate_keys_version(rt, incoming);
        }
        fields.set(rt, usize::from(layout.dict_field), new);
    } else {
        let Some(instance) = Gc::<Instance>::downcast(this) else {
            return Err(rt.raise(Exc::AttributeError, "This object has no __dict__"));
        };
        let current = instance.inline_dict();
        if new != current
            && let Some(incoming) = Gc::<Dict>::downcast(new)
        {
            dict::invalidate_keys_version(rt, incoming);
        }
        instance.set_inline_dict(rt, new);
    }
    Ok(())
}

/// CPython's `PyObject_GenericSetDict` (the `__dict__` of functions): as [`dict_set`], but
/// the dict cannot be deleted.
pub fn generic_dict_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    if value.is_none() {
        return Err(rt.raise(Exc::TypeError, "cannot delete __dict__"));
    }
    dict_set(rt, this, value)
}

/// The `__weakref__` attribute: the first weak reference to the object, or `None`;
/// `AttributeError` for an object whose type has no weak-reference support.
pub fn weakref_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = rt.type_of(this);
    if !mro::has_weakref(rt, ty) {
        return Err(rt.raise(Exc::AttributeError, "This object has no __weakref__"));
    }
    Ok(weakref::head(rt, this).map_or(Value::NONE, |r| r.value(rt)))
}

/// The `__slots__` member in field `index` of `obj`; `None` while it is unset. `obj` has
/// been checked to be an instance of the class that declared the member.
pub fn member_value(rt: &mut Rt, obj: Value, index: usize) -> PyResult<Option<Value>> {
    let fields = member_fields(rt, obj, index)?;
    let value = fields.get(index);
    Ok((!value.is_unbound()).then_some(value))
}

/// Sets (`Some`) or clears (`None`) the `__slots__` member in field `index` of `obj`.
pub fn set_member(rt: &mut Rt, obj: Value, index: usize, value: Option<Value>) -> PyResult<()> {
    let fields = member_fields(rt, obj, index)?;
    fields.set(rt, index, value.unwrap_or(Value::UNBOUND));
    Ok(())
}

/// The fields of `obj`, which must include `index`.
fn member_fields(rt: &mut Rt, obj: Value, index: usize) -> PyResult<Fields> {
    match rt.fields(obj) {
        Some(fields) if index < fields.len() => Ok(fields),
        _ => Err(rt.raise(Exc::SystemError, "slot member outside the object's fields")),
    }
}

/// The instance's attributes as a dict for reading its whole state (`__getstate__`, pickling):
/// the existing dict, the materialised inline values when any is set, or `None` when there is
/// no state.
pub fn state_dict(rt: &mut Rt, obj: Value) -> PyResult<Option<Gc<Dict>>> {
    if let Some(instance) = instance::inline_instance(obj) {
        let any = (0..instance.used()).any(|index| !instance.slot(index).is_unbound());
        return if any {
            materialize(rt, instance).map(Some)
        } else {
            Ok(None)
        };
    }
    Ok(existing_dict(rt, obj))
}

/// The value `obj` itself holds for `name`, ignoring its class.
///
/// The value `obj` itself holds for `name` (its inline value or its dict entry), ignoring the
/// class: what decides whether an instance attribute shadows a non-data descriptor or method
/// of the class (CPython's `LOAD_METHOD` instance-dict check). `None` when the instance holds
/// none.
///
/// Never materialises; runs no Python code for `str` names or JS symbols.
pub fn instance_attribute(rt: &mut Rt, obj: Value, name: Value) -> PyResult<Option<Value>> {
    if let Some(instance) = instance::inline_instance(obj) {
        let Some(key) = Gc::<Str>::downcast(name) else {
            return Ok(symbol_pairs(instance)
                .find_map(|(_, symbol, value)| (name == symbol).then_some(value)));
        };
        let _ = string::hash(rt, key);
        return Ok(key_index(rt.type_of(obj), key)
            .filter(|&index| index < instance.used())
            .map(|index| instance.slot(index))
            .filter(|value| !value.is_unbound()));
    }
    match existing_dict(rt, obj) {
        Some(namespace) => dict::lookup(rt, namespace, name),
        None => Ok(None),
    }
}

/// The method `obj.name(…)` calls with `obj` as its first argument, skipping the bound method
/// (CPython's `LOAD_METHOD`).
///
/// A `METHOD_DESCRIPTOR` found on `type(obj)` under the generic `__getattribute__` that no
/// instance attribute shadows. `None`: the caller binds through the ordinary attribute
/// lookup. The `LOAD_METHOD` slow paths of Python and JS share it.
///
/// Never materialises or allocates; runs no Python code for `str` names.
pub fn unbound_method(rt: &mut Rt, obj: Value, name: Value) -> PyResult<Option<Value>> {
    let Some(method) = callable_descriptor(rt, obj, name) else { return Ok(None) };
    Ok(instance_attribute(rt, obj, name)?.is_none().then_some(method))
}

/// Generic `LOAD_METHOD` / `PyObject_VectorcallMethod` lookup. Return an instance's
/// override directly, without a second lookup (a dict key comparison can run Python).
pub fn method_lookup(rt: &mut Rt, obj: Value, name: Value) -> PyResult<(Value, Value)> {
    if let Some(method) = callable_descriptor(rt, obj, name) {
        return Ok(match instance_attribute(rt, obj, name)? {
            Some(shadow) => (shadow, Value::NO_SELF),
            None => (method, obj),
        });
    }
    attribute::getattr(rt, obj, name).map(|value| (value, Value::NO_SELF))
}

fn callable_descriptor(rt: &Rt, obj: Value, name: Value) -> Option<Value> {
    let ty = rt.type_of(obj);
    let key = Gc::<Str>::downcast(name)?;
    if !attribute::uses_generic_getattribute(rt, ty) {
        return None;
    }
    mro::lookup_cached(rt, ty, key)
        .filter(|&value| rt.type_of(value).has_flags(TypeFlags::METHOD_DESCRIPTOR))
}

/// Moves `obj`'s inline values into a real dict (if it still has inline values) before its
/// class changes (`__class__` assignment): the new class has other shared keys.
pub fn materialize_inline(rt: &mut Rt, obj: Value) -> PyResult<()> {
    if let Some(instance) = instance::inline_instance(obj) {
        materialize(rt, instance)?;
    }
    Ok(())
}

// ── shared keys and inline values (§15.1) ───────────────────────────────────────────────

/// The shared keys of `ty` (a dict from interned name to its inline index, in insertion
/// order), if any key was added yet.
fn shared_keys(ty: Gc<Type>) -> Option<Gc<Dict>> {
    Gc::<Dict>::downcast(ty.shared_keys.get())
}

/// The index of `name` in `ty`'s shared keys (its instances' inline value slot).
///
/// One hash probe with the name's cached hash and an identity compare for interned names.
/// Never allocates or runs Python.
#[inline]
pub fn key_index(ty: Gc<Type>, name: Gc<Str>) -> Option<usize> {
    if let Some(hash) = string::cached_hash(name)
        && ty.shared_key_bloom.get() & bloom_bit(hash) == 0
    {
        return None;
    }
    let keys = shared_keys(ty)?;
    let index = dict::get_str(keys, name)?;
    Some(index.as_int() as usize)
}

/// The shared-key filter bit of a name with string hash `hash`.
#[inline(always)]
const fn bloom_bit(hash: i64) -> u64 {
    1 << (hash as u64 % 64)
}

/// Recomputes `ty`'s shared-key filter from its shared keys under the runtime's hash key,
/// for a heap image restored in another process (ADR 0213).
pub(crate) fn image_rebloom(rt: &Rt, ty: Gc<Type>) {
    let Some(keys) = shared_keys(ty) else {
        return;
    };
    let mut bloom = 0;
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(keys, &mut cursor) {
        if let Some(name) = Gc::<Str>::exact(key) {
            bloom |= bloom_bit(string::hash(rt, name));
        }
    }
    ty.shared_key_bloom.set(bloom);
}

/// The first unassigned index. Each bit in the symbol mask represents two slots, neither
/// of which has an entry in the shared string keys.
fn next_inline_index(ty: Gc<Type>, keys: Option<Gc<Dict>>) -> usize {
    keys.map_or(0, dict::len) + 2 * ty.shared_symbol_slots.get().count_ones() as usize
}

/// Appends `name` to `ty`'s shared keys when there is room, returning its index. A key
/// that shadows a class attribute re-assigns the class version (§15.1).
fn append_key(rt: &mut Rt, ty: Gc<Type>, name: Gc<Str>) -> PyResult<Option<usize>> {
    let capacity = usize::from(instance::capacity(rt, ty));
    let keys = shared_keys(ty);
    let index = next_inline_index(ty, keys);
    if index >= capacity {
        return Ok(None);
    }
    let keys = if let Some(keys) = keys {
        keys
    } else {
        let created = dict::new(rt)?;
        ty.shared_keys.set(rt, ty, created);
        Gc::<Dict>::downcast(created).expect("dict::new returns a dict")
    };
    let interned = intern::intern(rt, name)?;
    let position = Value::int(index as i64).expect("inline indices are small");
    dict::setitem(rt, keys, interned, position)?;
    let hash = string::hash(rt, name);
    ty.shared_key_bloom
        .set(ty.shared_key_bloom.get() | bloom_bit(hash));
    if mro::lookup(ty, name).is_some() {
        slots::type_modified(rt, ty, Change::Attribute)?;
    }
    Ok(Some(index))
}

/// Stores (`Some`) or deletes (`None`) `name` among `instance`'s inline values, keeping the
/// insertion order equal to the key order. `false` means the instance was materialised (or
/// the name was absent on delete): the caller continues with the dict.
fn store_inline(
    rt: &mut Rt,
    ty: Gc<Type>,
    instance: Gc<Instance>,
    name: Value,
    value: Option<Value>,
) -> PyResult<bool> {
    let Some(text) = Gc::<Str>::exact(name) else {
        materialize(rt, instance)?;
        return Ok(false);
    };
    let index = match (key_index(ty, text), value) {
        (Some(index), _) => Some(index),
        (None, Some(_)) => append_key(rt, ty, text)?,
        (None, None) => None,
    };
    // `append_key` may have run a collection or re-assigned versions, never Python code, so
    // the instance is still inline.
    let Some(index) = index else {
        if value.is_some() {
            materialize(rt, instance)?;
        }
        return Ok(false);
    };
    if index < instance.used() {
        let present = !instance.slot(index).is_unbound();
        let last = index + 1 == instance.used();
        return match value {
            Some(value) if present => {
                instance.set_slot(rt, index, value);
                Ok(true)
            }
            None if present => {
                if last {
                    instance.clear_last(rt);
                } else {
                    // Leaving an `UNBOUND` hole keeps the remaining set keys in key order,
                    // without materialising a dict; re-inserting at `index` while a later
                    // slot is still set falls through to `materialize` below.
                    instance.set_slot(rt, index, Value::UNBOUND);
                }
                Ok(true)
            }
            None => Ok(false),
            // Inserting before a set attribute would break "insertion order = key order".
            Some(_) => {
                materialize(rt, instance)?;
                Ok(false)
            }
        };
    }
    match value {
        Some(value) if index < instance.limit() => {
            instance.append_slot(rt, index, value);
            Ok(true)
        }
        Some(_) => {
            materialize(rt, instance)?;
            Ok(false)
        }
        None => Ok(false),
    }
}

/// The populated symbol pairs, in inline index (insertion) order.
fn symbol_pairs(instance: Gc<Instance>) -> impl Iterator<Item = (usize, Value, Value)> {
    let mut mask = instance.ty().shared_symbol_slots.get();
    core::iter::from_fn(move || {
        while mask != 0 {
            let index = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if index + 1 >= instance.used() {
                mask = 0;
                break;
            }
            let key = instance.slot(index);
            if !key.is_unbound() {
                return Some((index, key, instance.slot(index + 1)));
            }
        }
        None
    })
}

/// The inline key slot and its paired value when this instance owns `symbol`. The same
/// slot can hold a different symbol on another instance of the same class.
pub fn inline_symbol(obj: Value, symbol: Value) -> Option<(u32, Value)> {
    symbol_pairs(instance::inline_instance(obj)?)
        .find_map(|(index, key, value)| (key == symbol).then_some((index as u32, value)))
}

/// The own inline identity-keyed properties of `obj`, in insertion order. The JS runtime
/// supplies only identity-hashed symbols for these slots.
pub fn inline_symbol_properties(obj: Value) -> impl Iterator<Item = (Value, Value)> {
    instance::inline_instance(obj)
        .into_iter()
        .flat_map(symbol_pairs)
        .map(|(_, key, value)| (key, value))
}

/// The key slots of `obj`'s populated inline symbol pairs, in insertion order.
pub fn inline_symbol_positions(obj: Value) -> impl Iterator<Item = u32> {
    instance::inline_instance(obj)
        .into_iter()
        .flat_map(symbol_pairs)
        .map(|(index, _, _)| index as u32)
}

/// Sets or deletes an ordinary own symbol property in the inline storage of a JS instance.
///
/// `false` delegates to the normal dictionary path (which may materialise the instance).
/// Only the JS runtime calls this and `key` must be an identity-hashed symbol.
pub fn try_store_inline_symbol(
    rt: &mut Rt,
    obj: Value,
    key: Value,
    value: Option<Value>,
) -> PyResult<bool> {
    let Some(instance) = instance::inline_instance(obj) else {
        return Ok(false);
    };
    let ty = instance.ty();
    if ty.js_prototype.get().is_unbound() {
        return Ok(false);
    }
    if let Some((index, _, _)) = symbol_pairs(instance).find(|&(_, found, _)| found == key) {
        if let Some(value) = value {
            instance.set_slot(rt, index + 1, value);
        } else if index + 2 == instance.used() {
            instance.clear_last(rt); // value
            instance.clear_last(rt); // key
        } else {
            // The fallback deletes from the ordered, materialised dict.
            return Ok(false);
        }
        return Ok(true);
    }
    let Some(value) = value else {
        return Ok(true);
    };
    let mask = ty.shared_symbol_slots.get();
    let used = instance.used();
    let available = mask.checked_shr(used as u32).unwrap_or(0);
    let index = if available != 0 {
        used + available.trailing_zeros() as usize
    } else {
        let index = next_inline_index(ty, shared_keys(ty));
        if index + 1 >= instance.limit().min(u128::BITS as usize) {
            return Ok(false);
        }
        // No Python code runs here. If invalidation fails, no pair has been reserved.
        slots::type_modified(rt, ty, Change::Attribute)?;
        ty.shared_symbol_slots.set(mask | (1 << index));
        index
    };
    // No allocation or callback between the two stores: a pair is always traced together.
    instance.append_slot(rt, index, key);
    instance.append_slot(rt, index + 1, value);
    Ok(true)
}

/// Where [`try_store_inline_symbol`] would append a new pair to the JS instance `obj`
/// without growing its class's symbol mask.
///
/// `(used, index)`: the instance's current inline count and the pair's key slot. `None`
/// when `symbol` is already present, the class has no free pair position past `used`, or
/// the pair would not fit. The class version pins the mask; [`append_inline_symbol`]
/// rechecks the receiver.
pub fn inline_symbol_append_slot(obj: Value, symbol: Value) -> Option<(u32, u32)> {
    let instance = instance::inline_instance(obj)?;
    let ty = instance.ty();
    if ty.js_prototype.get().is_unbound() || symbol_pairs(instance).any(|(_, key, _)| key == symbol) {
        return None;
    }
    let used = instance.used();
    let available = ty.shared_symbol_slots.get().checked_shr(used as u32).unwrap_or(0);
    if available == 0 {
        return None;
    }
    let index = used + available.trailing_zeros() as usize;
    (index + 1 < instance.limit()).then_some((used as u32, index as u32))
}

/// Appends the new pair `key`, `value` at `index` when `obj` is still an inline JS instance
/// with exactly `used` inline values and no `key` pair.
///
/// That is the state [`inline_symbol_append_slot`] computed under the caller's class-version
/// guard. `false` stores nothing.
pub fn append_inline_symbol(rt: &Rt, obj: Value, used: u32, index: u32, key: Value, value: Value) -> bool {
    let Some(instance) = instance::inline_instance(obj) else { return false };
    let (used, index) = (used as usize, index as usize);
    if instance.used() != used || index + 1 >= instance.limit() || symbol_pairs(instance).any(|(_, found, _)| found == key) {
        return false;
    }
    // No allocation or callback between the two stores: a pair is always traced together.
    instance.append_slot(rt, index, key);
    instance.append_slot(rt, index + 1, value);
    true
}

/// Moves `instance`'s inline values into a new dict, in key order, and makes the dict its
/// storage for good (§15.1). Keys are exact strings and VM-owned identity-hashed symbols.
fn materialize(rt: &mut Rt, instance: Gc<Instance>) -> PyResult<Gc<Dict>> {
    let ty = instance.ty();
    let created = dict::new(rt)?;
    let namespace = Gc::<Dict>::downcast(created).expect("dict::new returns a dict");
    let mut symbols = symbol_pairs(instance).peekable();
    if let Some(keys) = shared_keys(ty) {
        // Both streams are in index order. The symbol mask holds positions, never keys.
        let mut cursor = 0;
        while let Some((key, position)) = dict::next_item(keys, &mut cursor) {
            let index = position.as_int() as usize;
            if index >= instance.used() {
                break;
            }
            while let Some((_, key, value)) = symbols.next_if(|&(symbol, _, _)| symbol < index) {
                dict::setitem(rt, namespace, key, value)?;
            }
            let value = instance.slot(index);
            if !value.is_unbound() {
                dict::setitem(rt, namespace, key, value)?;
            }
        }
    }
    for (_, key, value) in symbols {
        dict::setitem(rt, namespace, key, value)?;
    }
    let layout = ty.layout();
    if instance::has_inline_dict(layout) {
        instance.set_inline_dict(rt, created);
    } else {
        instance
            .fields()
            .set(rt, usize::from(layout.dict_field), created);
        instance.retire_inline();
    }
    Ok(namespace)
}

// ── cache probes (§15.3) ────────────────────────────────────────────────────────────────

/// How an instance's dict or inline storage could shadow a class attribute a cache recorded (§15.2).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShadowCheck {
    /// Instances have no `__dict__`: nothing to check.
    None,
    /// A hit requires trailing field `field` (the `__dict__`) to be `UNBOUND`.
    NoDict {
        /// The `__dict__` field index.
        field: u32,
    },
    /// `key` is in the class's shared keys at inline slot `index`: a hit requires trailing
    /// field `field` (the `__dict__`) to be `UNBOUND` and inline slot `index` to be unset.
    NoDictAndUnset {
        /// The `__dict__` field index.
        field: u32,
        /// The shared-key inline slot index (`<= 255`).
        index: u32,
    },
}

impl ShadowCheck {
    /// Encoded cache word for [`Self::None`].
    pub const NONE_WORD: u32 = u32::MAX;
    /// Tag bit marking [`Self::NoDictAndUnset`] in [`Self::encode`] (leaves bit 31 free).
    const UNSET_TAG: u32 = 1 << 30;

    /// Packs this shadow check into one `u32` cache word.
    #[inline(always)]
    #[must_use]
    pub const fn encode(self) -> u32 {
        match self {
            Self::None => Self::NONE_WORD,
            Self::NoDict { field } => field,
            Self::NoDictAndUnset { field, index } => {
                debug_assert!(field <= u16::MAX as u32 && index <= 0xFF);
                Self::UNSET_TAG | ((index & 0xFF) << 16) | (field & 0xFFFF)
            }
        }
    }

    /// Unpacks a `u32` cache word written by [`Self::encode`].
    #[inline(always)]
    #[must_use]
    pub const fn decode(word: u32) -> Self {
        if word == Self::NONE_WORD {
            Self::None
        } else if word & Self::UNSET_TAG != 0 {
            Self::NoDictAndUnset {
                field: word & 0xFFFF,
                index: (word >> 16) & 0xFF,
            }
        } else {
            Self::NoDict { field: word }
        }
    }

    /// The `__dict__` trailing field index guarded by this check, if any.
    #[inline(always)]
    #[must_use]
    pub const fn dict_field(self) -> Option<u32> {
        match self {
            Self::None => None,
            Self::NoDict { field } | Self::NoDictAndUnset { field, .. } => Some(field),
        }
    }
}

/// What `obj.name` resolves to, for specialising a load site (§15.3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LoadPlan {
    /// Inline value `index` (hit: [`instance::inline_value`]).
    InlineValue {
        /// Guard: `type(obj).version`.
        type_version: u32,
        /// The shared-key index.
        index: u32,
    },
    /// A `__slots__` member field (hit: [`instance::field`] not `UNBOUND`).
    Field {
        /// Guard: `type(obj).version`.
        type_version: u32,
        /// The field index.
        field: u32,
    },
    /// An entry of the instance's (materialised or ordinary) `__dict__` (hit: [`dict_value`]).
    DictValue {
        /// Guard: `type(obj).version`.
        type_version: u32,
        /// Guard: the instance dict's `keys_version`.
        keys_version: u32,
        /// The entry index.
        index: u32,
    },
    /// A plain class attribute (no `__get__`).
    ClassValue {
        /// Guard: `type(obj).version`.
        type_version: u32,
        /// The attribute.
        value: Value,
        /// The instance-dict check.
        shadow: ShadowCheck,
    },
    /// A method: `obj.name` is `function` bound to `obj`.
    Method {
        /// Guard: `type(obj).version`.
        type_version: u32,
        /// A `METHOD_DESCRIPTOR` value (Python function, method descriptor, slot wrapper).
        function: Value,
        /// The instance-dict check.
        shadow: ShadowCheck,
    },
    /// A `property` with a getter: `getter(obj)`.
    Property {
        /// Guard: `type(obj).version`.
        type_version: u32,
        /// The getter.
        getter: Value,
    },
    /// A builtin `getset_descriptor` of a base of `type(obj)` (`exc.args`, `obj.__class__`):
    /// the hit is `descr::getset_get(rt, descriptor, obj)`; the version guard proves the
    /// receiver check.
    NativeGetter {
        /// Guard: `type(obj).version`.
        type_version: u32,
        /// The `getset_descriptor`.
        descriptor: Value,
    },
    /// A data descriptor of a user class: `type(descriptor).__get__(descriptor, obj, type)`.
    Descriptor {
        /// Guard: `type(obj).version`.
        type_version: u32,
        /// The descriptor.
        descriptor: Value,
        /// Guard: `type(descriptor).version`.
        descriptor_type_version: u32,
    },
    /// `obj` is a class and `obj.name` is the plain class attribute `value`.
    TypeAttribute {
        /// Guard: the metaclass version, `type(obj).version`.
        type_version: u32,
        /// Guard: `obj.version`.
        class_version: u32,
        /// The attribute.
        value: Value,
    },
    /// Do not specialise.
    Generic,
}

/// What `obj.name = value` does, for specialising a store site (§15.3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StorePlan {
    /// Overwrite inline value `index` when it is set (hit: [`instance::set_inline_value`]).
    InlineValue {
        /// Guard: `type(obj).version`.
        type_version: u32,
        /// The shared-key index.
        index: u32,
    },
    /// A `__slots__` member field (hit: [`instance::set_field`]).
    Field {
        /// Guard: `type(obj).version`.
        type_version: u32,
        /// The field index.
        field: u32,
    },
    /// A `property` with a setter: `setter(obj, value)`.
    Property {
        /// Guard: `type(obj).version`.
        type_version: u32,
        /// The setter.
        setter: Value,
    },
    /// Overwrite an existing entry of the instance's `__dict__` (hit: [`set_dict_value`]).
    DictValue {
        /// Guard: `type(obj).version`.
        type_version: u32,
        /// Guard: the instance dict's `keys_version`.
        keys_version: u32,
        /// The entry index.
        index: u32,
    },
    /// Do not specialise.
    Generic,
}

/// What `obj.name(…)` calls, for specialising a method-call site (§15.3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MethodPlan {
    /// Call `function(obj, …)`; hit check: [`method_hit`].
    Method {
        /// Guard: `type(obj).version`.
        type_version: u32,
        /// A `METHOD_DESCRIPTOR` value.
        function: Value,
        /// The instance-dict check.
        shadow: ShadowCheck,
    },
    /// `obj` is a class and `obj.name(…)` calls `value` as `call` says, without the object
    /// `obj.name` would make (a bound class method); hit check: the two versions.
    OnClass {
        /// Guard: the metaclass version, `type(obj).version`.
        type_version: u32,
        /// Guard: `obj.version` (unique: it also fixes `obj`).
        class_version: u32,
        /// The attribute found in `obj`'s MRO.
        value: Value,
        /// How the call takes it.
        call: ClassCall,
    },
    /// Do not specialise.
    Generic,
}

/// How `cls.name(…)` calls the attribute of a [`MethodPlan::OnClass`] plan.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClassCall {
    /// `value(…)`: a plain value, a Python function or a native method descriptor, which
    /// class access returns as found.
    Unbound,
    /// `value(cls, …)`: a builtin `classmethod_descriptor` (`bytes.fromhex`, `dict.fromkeys`)
    /// whose owner `cls` derives from.
    ClassDescriptor,
    /// `callable(…)` of an exact `staticmethod` (`value`), read at each use: `__init__` can
    /// replace it.
    StaticWrapper,
    /// `callable(cls, …)` of an exact `classmethod` (`value`), read at each use.
    ClassWrapper,
}

/// The hit check of a [`MethodPlan::Method`] or method/class-value [`LoadPlan`]: the version
/// guard and the shadow check. No Python, no allocation.
#[inline(always)]
pub fn method_hit(rt: &Rt, obj: Value, type_version: u32, shadow: ShadowCheck) -> bool {
    type_version != 0
        && rt.type_of(obj).version.get() == type_version
        && match shadow {
            ShadowCheck::None => true,
            ShadowCheck::NoDict { field } => instance::field(rt, obj, field).is_unbound(),
            ShadowCheck::NoDictAndUnset { field, index } => {
                instance::field(rt, obj, field).is_unbound()
                    && instance::inline_value(obj, index).is_none()
            }
        }
}

/// The interned name and the type of a probe, or `None` when the site must stay generic.
fn probe_subject(rt: &Rt, obj: Value, name: Value) -> Option<(Gc<Type>, Gc<Str>, u32)> {
    let key = Gc::<Str>::exact(name)?;
    string::cached_hash(key)?;
    let ty = rt.type_of(obj);
    let version = ty.version.get();
    (version != 0).then_some((ty, key, version))
}

/// The instance-dict (and, when `key` is a shared key of `ty`, inline-slot) check for a
/// class attribute `key` found for instances of `ty`.
///
/// `None` when instances keep a dict the check cannot see (classes, modules, C types): the
/// site stays generic. Never allocates or runs Python.
pub fn shadow_check(ty: Gc<Type>, key: Gc<Str>) -> Option<ShadowCheck> {
    let layout = ty.layout();
    if layout.kind == Some(ObjKind::Type)
        || layout.kind == Some(ObjKind::Module)
        || layout.kind == Some(ObjKind::CObject)
    {
        // C types may keep a dict in a C slot (`tp_dictoffset`): no cached shadow check.
        return None;
    }
    if !layout.has_dict() {
        return Some(ShadowCheck::None);
    }
    let field = u32::from(layout.dict_field);
    if let Some(index) = key_index(ty, key) {
        let index = u32::try_from(index).ok().filter(|&index| index <= 0xFF)?;
        return Some(ShadowCheck::NoDictAndUnset { field, index });
    }
    Some(ShadowCheck::NoDict { field })
}

/// The plan for a class attribute found for instances (no instance value): method, plain
/// value or nothing.
fn class_attribute_plan(
    rt: &Rt,
    ty: Gc<Type>,
    key: Gc<Str>,
    version: u32,
    found: Value,
) -> LoadPlan {
    let Some(shadow) = shadow_check(ty, key) else {
        return LoadPlan::Generic;
    };
    if rt.has_type_flags(found, TypeFlags::METHOD_DESCRIPTOR) {
        return LoadPlan::Method {
            type_version: version,
            function: found,
            shadow,
        };
    }
    if slots::is_descriptor(rt, found) {
        return LoadPlan::Generic;
    }
    LoadPlan::ClassValue {
        type_version: version,
        value: found,
        shadow,
    }
}

/// A `staticmethod` or `classmethod` that `obj.name` finds on `type(obj)` (see
/// [`probe_wrapped_method`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct WrappedMethod {
    /// Guard: `type(obj).version` (it also pins the wrapper found).
    pub type_version: u32,
    /// The exact `staticmethod` or `classmethod` object; its callable is read at each use,
    /// since `__init__` can replace it.
    pub wrapper: Value,
    /// True for a `classmethod` (called with `type(obj)` first), false for a `staticmethod`.
    pub class: bool,
    /// The instance-dict check (a wrapper is not a data descriptor, so a dict entry wins).
    pub shadow: ShadowCheck,
}

/// The `obj.name(...)` call through an exact `staticmethod` or `classmethod` on `obj`'s type.
///
/// `obj` is an instance (not a class) whose method load can skip the descriptor call: `None`
/// for anything else. No Python, no allocation.
pub fn probe_wrapped_method(rt: &Rt, obj: Value, name: Value) -> Option<WrappedMethod> {
    let (ty, key, version) = probe_subject(rt, obj, name)?;
    if Gc::<Type>::downcast(obj).is_some() || ty.has_flags(TypeFlags::CUSTOM_GETATTRIBUTE) {
        return None;
    }
    let wrapper = mro::lookup_cached(rt, ty, key)?;
    let class = if rt.is_exact(wrapper, BuiltinType::StaticMethod) {
        false
    } else if rt.is_exact(wrapper, BuiltinType::ClassMethod) {
        true
    } else {
        return None;
    };
    Some(WrappedMethod {
        type_version: version,
        wrapper,
        class,
        shadow: shadow_check(ty, key)?,
    })
}

/// Describes how `obj.name` resolves, without running Python, allocating or raising (§15.3).
pub fn probe_load(rt: &mut Rt, obj: Value, name: Value) -> PyResult<LoadPlan> {
    let Some((ty, key, version)) = probe_subject(rt, obj, name) else {
        return Ok(LoadPlan::Generic);
    };
    if let Some(class) = Gc::<Type>::downcast(obj) {
        return Ok(type_attribute_plan(rt, ty, class, key, version));
    }
    if ty.has_flags(TypeFlags::CUSTOM_GETATTRIBUTE) {
        return Ok(LoadPlan::Generic);
    }
    let found = mro::lookup_cached(rt, ty, key);
    if let Some(descriptor) = found
        && slots::is_data_descriptor(rt, descriptor)
    {
        return Ok(data_descriptor_plan(rt, ty, version, descriptor));
    }
    // A class attribute whose type is a class could gain `__get__`/`__set__` without the
    // owner's version changing, so nothing is cached in its presence (except as a guarded
    // `Descriptor` above).
    if found.is_some_and(|value| !stable_kind(rt, value)) {
        return Ok(LoadPlan::Generic);
    }
    if let Some(index) = key_index(ty, key)
        && instance::inline_value(obj, index as u32).is_some()
    {
        return Ok(LoadPlan::InlineValue {
            type_version: version,
            index: index as u32,
        });
    }
    if let Some(namespace) = existing_dict(rt, obj)
        && let Some(index) = dict::str_entry_index(namespace, key)
    {
        let keys_version = dict::keys_version(rt, namespace);
        // JavaScript descriptor metadata (an accessor, a read-only entry) decides the
        // entry's meaning; attaching it changes the keys version.
        if keys_version == 0 || dict::metadata(namespace).is_some() {
            return Ok(LoadPlan::Generic);
        }
        return Ok(LoadPlan::DictValue {
            type_version: version,
            keys_version,
            index,
        });
    }
    Ok(match found {
        Some(found) => class_attribute_plan(rt, ty, key, version, found),
        None => LoadPlan::Generic,
    })
}

/// True when `value`'s type is an immutable builtin or static type, so whether `value` is a
/// descriptor, and of which kind, cannot change without a version change of its owner. A
/// mutable static type (`typing.Generic`, the import system's classes) can gain `__get__`.
fn stable_kind(rt: &Rt, value: Value) -> bool {
    let ty = rt.type_of(value);
    !ty.has_flags(TypeFlags::HEAP_TYPE) && ty.has_flags(TypeFlags::IMMUTABLE)
}

/// The plan for a data descriptor found on `ty`.
fn data_descriptor_plan(rt: &Rt, ty: Gc<Type>, version: u32, descriptor: Value) -> LoadPlan {
    if let Some((owner, field)) = descr::member_field(descriptor) {
        // A member of an unrelated class (`y2 = A.x` in `B`) raises on access instead.
        if !mro::is_subtype(ty, owner) {
            return LoadPlan::Generic;
        }
        return LoadPlan::Field {
            type_version: version,
            field: u32::from(field),
        };
    }
    if rt.is_exact(descriptor, BuiltinType::Property)
        && let Some(getter) = descr::cached_getter(descriptor)
    {
        return LoadPlan::Property {
            type_version: version,
            getter,
        };
    }
    if rt.is_exact(descriptor, BuiltinType::GetSetDescriptor)
        && descr::getset_owner(descriptor).is_some_and(|owner| mro::is_subtype(ty, owner))
    {
        return LoadPlan::NativeGetter {
            type_version: version,
            descriptor,
        };
    }
    let descriptor_type = rt.type_of(descriptor);
    let descriptor_type_version = descriptor_type.version.get();
    if descriptor_type.has_flags(TypeFlags::HEAP_TYPE) && descriptor_type_version != 0 {
        return LoadPlan::Descriptor {
            type_version: version,
            descriptor,
            descriptor_type_version,
        };
    }
    LoadPlan::Generic
}

/// The plan for `class.name`: an attribute of the class's MRO that class access returns as
/// found (a plain value, or a native method or slot wrapper descriptor such as
/// `object.__setattr__`, whose `__get__(None, class)` is itself), with no metaclass data
/// descriptor of that name.
fn type_attribute_plan(
    rt: &Rt,
    metatype: Gc<Type>,
    class: Gc<Type>,
    key: Gc<Str>,
    version: u32,
) -> LoadPlan {
    let class_version = class.version.get();
    let default = rt.ty(BuiltinType::Type).slot(Slot::GetAttribute);
    if class_version == 0 || metatype.slot(Slot::GetAttribute) != default {
        return LoadPlan::Generic;
    }
    if mro::lookup_cached(rt, metatype, key)
        .is_some_and(|meta| slots::is_data_descriptor(rt, meta) || !stable_kind(rt, meta))
    {
        return LoadPlan::Generic;
    }
    match mro::lookup_cached(rt, class, key) {
        Some(value)
            if stable_kind(rt, value)
                && (!slots::is_descriptor(rt, value)
                    || matches!(
                        descr::native_entry(value),
                        Some(descr::NativeEntry::Unbound { .. })
                    )) =>
        {
            LoadPlan::TypeAttribute {
                type_version: version,
                class_version,
                value,
            }
        }
        _ => LoadPlan::Generic,
    }
}

/// The plan of `cls.name(…)` for the class `cls` (`obj`): under `type.__getattribute__`, with
/// no data descriptor or unstable value under the name on the metaclass (which would come
/// first), the attribute found in the class's MRO when calling it needs no bound object
/// ([`ClassCall`]). A `classmethod_descriptor` is taken only for a class deriving from its
/// owner, so a misplaced one still raises at the load. No Python, no allocation.
fn class_method_plan(rt: &Rt, obj: Value, class: Gc<Type>, name: Value) -> MethodPlan {
    let Some((metatype, key, type_version)) = probe_subject(rt, obj, name) else {
        return MethodPlan::Generic;
    };
    let class_version = class.version.get();
    let default = rt.ty(BuiltinType::Type).slot(Slot::GetAttribute);
    if class_version == 0 || metatype.slot(Slot::GetAttribute) != default {
        return MethodPlan::Generic;
    }
    if mro::lookup_cached(rt, metatype, key)
        .is_some_and(|meta| slots::is_data_descriptor(rt, meta) || !stable_kind(rt, meta))
    {
        return MethodPlan::Generic;
    }
    let Some(value) = mro::lookup_cached(rt, class, key) else {
        return MethodPlan::Generic;
    };
    let call = if rt.is_exact(value, BuiltinType::ClassMethod) {
        ClassCall::ClassWrapper
    } else if rt.is_exact(value, BuiltinType::StaticMethod) {
        ClassCall::StaticWrapper
    } else if let Some(owner) = descr::class_method_owner(rt, value) {
        if !mro::is_subtype(class, owner) {
            return MethodPlan::Generic;
        }
        ClassCall::ClassDescriptor
    } else if stable_kind(rt, value)
        && (!slots::is_descriptor(rt, value)
            || rt.is_exact(value, BuiltinType::Function)
            || matches!(descr::native_entry(value), Some(descr::NativeEntry::Unbound { .. })))
    {
        ClassCall::Unbound
    } else {
        return MethodPlan::Generic;
    };
    MethodPlan::OnClass {
        type_version,
        class_version,
        value,
        call,
    }
}

/// Describes how `obj.name = value` would store, without running Python (§15.3).
pub fn probe_store(rt: &mut Rt, obj: Value, name: Value) -> PyResult<StorePlan> {
    if rt.type_of(obj).has_flags(TypeFlags::CUSTOM_SETATTR) {
        return Ok(StorePlan::Generic);
    }
    probe_generic_store(rt, obj, name)
}

/// Describes how `object.__setattr__(obj, name, value)` would store, without running Python
/// (§15.3).
///
/// [`probe_store`]'s plan without regard to the class's own `__setattr__`, which the call
/// bypasses (a frozen dataclass's generated `__init__`).
pub fn probe_generic_store(rt: &mut Rt, obj: Value, name: Value) -> PyResult<StorePlan> {
    let Some((ty, key, version)) = probe_subject(rt, obj, name) else {
        return Ok(StorePlan::Generic);
    };
    if Gc::<Type>::downcast(obj).is_some() {
        return Ok(StorePlan::Generic);
    }
    let found = mro::lookup_cached(rt, ty, key);
    if found.is_some_and(|value| !stable_kind(rt, value) && !slots::is_data_descriptor(rt, value)) {
        return Ok(StorePlan::Generic);
    }
    if let Some(descriptor) = found
        && slots::is_data_descriptor(rt, descriptor)
    {
        if let Some((owner, field)) = descr::member_field(descriptor) {
            if !mro::is_subtype(ty, owner) {
                return Ok(StorePlan::Generic);
            }
            return Ok(StorePlan::Field {
                type_version: version,
                field: u32::from(field),
            });
        }
        if rt.is_exact(descriptor, BuiltinType::Property)
            && let Some(setter) = descr::cached_setter(descriptor)
        {
            return Ok(StorePlan::Property {
                type_version: version,
                setter,
            });
        }
        return Ok(StorePlan::Generic);
    }
    if instance::inline_instance(obj).is_some() {
        // A name the class has not seen yet gets its shared key now: the store that follows
        // would append it at exactly this index anyway, and the site can then cache the append.
        let index = match key_index(ty, key) {
            Some(index) => Some(index),
            None => append_key(rt, ty, key)?,
        };
        let version = ty.version.get();
        if let Some(index) = index
            && version != 0
            && index < usize::from(instance::capacity(rt, ty))
        {
            return Ok(StorePlan::InlineValue {
                type_version: version,
                index: index as u32,
            });
        }
    }
    if let Some(namespace) = existing_dict(rt, obj)
        && let Some(index) = dict::str_entry_index(namespace, key)
    {
        let keys_version = dict::keys_version(rt, namespace);
        if keys_version != 0 && dict::metadata(namespace).is_none() {
            return Ok(StorePlan::DictValue {
                type_version: version,
                keys_version,
                index,
            });
        }
    }
    Ok(StorePlan::Generic)
}

/// The hit of a [`LoadPlan::DictValue`]: the entry, when `type(obj).version` and the instance
/// dict's `keys_version` both still match; `None` (take the miss path) otherwise.
///
/// Safe on any value; no Python, no allocation.
#[inline(always)]
pub fn dict_value(
    rt: &Rt,
    obj: Value,
    type_version: u32,
    keys_version: u32,
    index: u32,
) -> Option<Value> {
    if type_version == 0 || rt.type_of(obj).version.get() != type_version {
        return None;
    }
    let namespace = existing_dict(rt, obj)?;
    if keys_version == 0 || namespace.keys_version.get() != keys_version {
        return None;
    }
    // SAFETY: `index` came from `dict::str_entry_index` on a dict with this nonzero keys
    // version; every insertion, deletion or layout change re-assigns that version, and versions
    // are globally unique, so this is the same dict's same live entry.
    Some(unsafe { dict::value_at(namespace, index) })
}

/// The hit of a [`StorePlan::DictValue`]: overwrites the entry when both guards match and
/// returns `true`; `false` (take the miss path) otherwise. Safe on any value.
#[inline(always)]
pub fn set_dict_value(rt: &Rt, obj: Value, guards: (u32, u32), index: u32, value: Value) -> bool {
    let (type_version, keys_version) = guards;
    if type_version == 0 || rt.type_of(obj).version.get() != type_version {
        return false;
    }
    let Some(namespace) = existing_dict(rt, obj) else {
        return false;
    };
    if keys_version == 0 || namespace.keys_version.get() != keys_version {
        return false;
    }
    // SAFETY: as in `dict_value`; overwriting a value keeps the keys version.
    unsafe { dict::set_value_at(rt, namespace, index, value) };
    true
}

/// Describes what `obj.name(…)` calls, without running Python (§15.3).
pub fn probe_method(rt: &mut Rt, obj: Value, name: Value) -> PyResult<MethodPlan> {
    if let Some(class) = Gc::<Type>::downcast(obj) {
        return Ok(class_method_plan(rt, obj, class, name));
    }
    Ok(match probe_load(rt, obj, name)? {
        LoadPlan::Method {
            type_version,
            function,
            shadow,
        } => MethodPlan::Method {
            type_version,
            function,
            shadow,
        },
        _ => MethodPlan::Generic,
    })
}
