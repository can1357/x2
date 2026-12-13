//! Strict unmapped `arguments`. The list holds the original dense indices until an
//! ordinary property mutation needs a dictionary. After that, only the dictionary
//! represents own properties; in particular a deleted index or `length` stays gone.

use abi::{Value, rooted};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::typeobj::Type;
use objects::{BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, attrs, descr, typeops};

use super::ops_helpers::{canonical_index, integer_to_string, lookup_chain};
use super::properties::{self, Property};
use super::{StateKey, int_value, name, state_rt, str_is, type_error, type_rt, vm_of};
use crate::TypeKey;

static TYPE: TypeKey = TypeKey::new("js.Arguments");
static THROWER: StateKey = StateKey::new("js.%ThrowTypeError%");
static THROWER_DEF: MethodDef = MethodDef::method(
    "", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: restricted },
);

fn install(rt: &mut Rt) -> PyResult<Gc<Type>> {
    let base = rt.ty(BuiltinType::List);
    let ty = super::native_expando::new_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "Arguments",
            module: "js",
            doc: None,
            layout: base.layout(),
            flags: TypeFlags::NONE,
            methods: &[],
        },
        &[base],
    )?;
    vm_of(rt).register_type(&TYPE, ty);
    Ok(ty)
}

/// Collects explicit arguments before defaults, rest binding, or local assignments.
pub fn original_arguments(rt: &mut Rt, values: &[Value]) -> PyResult<Value> {
    let ty = type_rt(rt, &TYPE).map_or_else(|| install(rt), Ok)?;
    let args = list::new_empty(rt, ty)?;
    list::extend_from_slice(rt, args, values)?;
    Ok(args.value(rt))
}

#[inline]
pub(super) fn items(rt: &Rt, value: Value) -> Option<Gc<List>> {
    if !value.is_obj() {
        return None;
    }
    let items = Gc::<List>::downcast(value)?;
    (type_rt(rt, &TYPE) == Some(rt.type_of(value))).then_some(items)
}

/// Lists usable by array builtins, excluding strict arguments' private representation.
#[inline]
pub(super) fn array_items(rt: &Rt, value: Value) -> Option<Gc<List>> {
    let list = Gc::<List>::downcast(value)?;
    (value.is_list() || type_rt(rt, &TYPE) != Some(rt.type_of(value))).then_some(list)
}

pub(super) fn is_array(rt: &Rt, value: Value) -> bool {
    array_items(rt, value).is_some()
}

fn length(items: Gc<List>) -> Property {
    Property::data(int_value(list::len(items) as i64), true, false, true)
}

fn restricted(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Err(type_error(rt, "'callee' may not be accessed on strict mode arguments"))
}

/// Both halves of every strict arguments `callee` use the same frozen intrinsic.
fn callee(rt: &mut Rt) -> PyResult<Property> {
    let mut thrower = state_rt(rt, &THROWER);
    if thrower.is_unbound() {
        thrower = descr::new_native_function(rt, &THROWER_DEF, Value::NONE)?;
        rooted(rt, 1, |rt, roots| {
            roots.set(0, thrower);
            let storage = super::native_props::materialize(rt, thrower)?.expect("native function");
            properties::seal(rt, storage, true)
        })?;
        let existing = state_rt(rt, &THROWER);
        if existing.is_unbound() {
            vm_of(rt).set_state(&THROWER, thrower);
        } else {
            // Allocation may have reentered and exposed this singleton already.
            thrower = existing;
        }
    }
    Ok(Property::accessor_pair(thrower, thrower, false, false))
}

fn iterator(rt: &Rt) -> Property {
    Property::data(state_rt(rt, &super::control::ARRAY_VALUES), true, false, true)
}

/// `[[GetOwnProperty]]` before materialization. `key` is already a property key.
pub(super) fn virtual_own(rt: &mut Rt, items: Gc<List>, key: Value) -> PyResult<Option<Property>> {
    if let Some(text) = Gc::<Str>::exact(key) {
        if str_is(text, "length") {
            return Ok(Some(length(items)));
        }
        if str_is(text, "callee") {
            return callee(rt).map(Some);
        }
        if let Some(value) = canonical_index(key).and_then(|i| list::item_at(items, i)) {
            return Ok(Some(Property::data(value, true, true, true)));
        }
    } else if super::control::is_iterator_key(rt, key) {
        return Ok(Some(iterator(rt)));
    }
    Ok(None)
}

/// Publish a complete ordinary property map before retiring the dense values.
pub(super) fn materialize(rt: &mut Rt, obj: Value, items: Gc<List>) -> PyResult<Gc<Dict>> {
    if let Some(storage) = attrs::existing_dict(rt, obj) {
        return Ok(storage);
    }
    // An allocation observer may mutate these arguments while we build the map.
    // Route even an in-bounds index store through materialization for this window:
    // a reentrant writer publishes its complete map, never edits an already copied slot.
    let was_locked = list::is_js_locked(items);
    list::set_js_locked(items, true);
    let result = rooted(rt, 3, |rt, roots| {
        roots.set(0, obj);
        let created = dict::new(rt)?;
        roots.set(1, created);
        let storage = Gc::<Dict>::exact(created).expect("fresh dict");
        for index in 0..list::len(items) {
            let key = integer_to_string(rt, index as i64)?;
            roots.set(2, key);
            let Some(value) = list::item_at(items, index) else {
                // A nested materialization retired the dense values during allocation.
                return Ok(attrs::existing_dict(rt, obj).expect("published arguments properties"));
            };
            dict::set_js_property(rt, storage, key, value)?;
        }
        let key = name(rt, "length")?;
        properties::save(rt, storage, key, length(items))?;
        let key = name(rt, "callee")?;
        let property = callee(rt)?;
        properties::save(rt, storage, key, property)?;
        let key = super::symbols::iterator(rt, false);
        let property = iterator(rt);
        properties::save(rt, storage, key, property)?;
        if let Some(existing) = attrs::existing_dict(rt, obj) {
            return Ok(existing);
        }
        attrs::dict_set(rt, obj, Some(created))?;
        list::truncate(items, 0);
        Ok(storage)
    });
    list::set_js_locked(items, was_locked);
    result
}

/// `[[Get]]` / `[[HasProperty]]` never consult the backing Python list's type.
pub(super) fn lookup(rt: &mut Rt, items: Gc<List>, key: Value, read: bool) -> PyResult<Option<Value>> {
    let obj = items.value(rt);
    if let Some(index) = canonical_index(key)
        && let Some(value) = list::item_at(items, index)
    {
        return Ok(Some(if read { value } else { Value::TRUE }));
    }
    let key = properties::key(rt, key)?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, key);
        let own = match attrs::existing_dict(rt, obj) {
            Some(storage) => properties::own(rt, storage, key)?,
            None => virtual_own(rt, items, key)?,
        };
        if let Some(property) = own {
            return if read { property.read(rt, obj).map(Some) } else { Ok(Some(Value::TRUE)) };
        }
        // `Object.prototype`, or what `Object.setPrototypeOf` put in its property table.
        let proto = properties::object_prototype(rt, obj)?;
        lookup_chain(rt, proto, obj, key, read)
    })
}
