//! A JS array's own properties beyond its elements: named properties (expandos, symbol
//! keys), element attributes other than the default writable/enumerable/configurable,
//! accessor elements, a read-only `length` and non-extensibility.
//!
//! An array is an exact list; these live in an ordinary property dict kept in the list's
//! JS properties slot (allocated only when first needed). In that dict:
//! - non-index keys are the named own properties, with their descriptors;
//! - a canonical index key holds the attributes of that element: for a data element the
//!   list slot keeps the value (the dict entry's value is not read), an accessor element is
//!   a hole in the list;
//! - `length` holds the length's attributes only when it is read-only;
//! - non-extensibility is the dict's own.
//!
//! Whenever the array has any element override, a read-only length or is not extensible,
//! the list is *locked* ([`list::is_js_locked`]): element stores and the mutating
//! `Array.prototype` methods then take the attribute-checking paths in this module.

use abi::{Value, rooted};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{Gc, PyResult, Rt};

use super::ops_helpers::{MAX_CHAIN, integer_to_string, js_to_number, property_index, resize_list, set_index};
use super::properties::{self, Attributes, Descriptor, Outcome, Property};
use super::{JS_ARRAY_PROTO_KEY, call_this, int_value, name, range_error, rust_text, state_rt, str_is, type_error};

/// The array's property dict, if it has one.
pub(super) fn storage(items: Gc<List>) -> Option<Gc<Dict>> {
    list::js_properties(items).and_then(Gc::<Dict>::exact)
}

fn storage_or_create(rt: &mut Rt, items: Gc<List>) -> PyResult<Gc<Dict>> {
    if let Some(existing) = storage(items) {
        return Ok(existing);
    }
    let created = dict::new(rt)?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, created);
        list::set_js_properties(rt, items, Some(created))?;
        Ok(Gc::<Dict>::exact(created).expect("a fresh dict"))
    })
}

/// The array's `[[Prototype]]` unless `Object.setPrototypeOf` changed it: `Array.prototype`,
/// or for an instance of a class extending `Array` its class's prototype.
pub(super) fn array_prototype(rt: &mut Rt, items: Gc<List>) -> PyResult<Value> {
    if let Some(proto) = storage(items).and_then(|storage| properties::prototype(rt, storage)) {
        return Ok(proto);
    }
    let value = items.value(rt);
    if Gc::<List>::exact(value).is_none() {
        let class = rt.type_of(value);
        if super::class_prototype::has_view(class) {
            return super::class_prototype::prototype_of_class(rt, class);
        }
    }
    Ok(state_rt(rt, &JS_ARRAY_PROTO_KEY))
}

/// The array's `[[SetPrototypeOf]]`, reporting a refusal.
pub(super) fn set_prototype(rt: &mut Rt, items: Gc<List>, proto: Value) -> PyResult<Outcome> {
    if array_prototype(rt, items)? == proto {
        return Ok(Ok(()));
    }
    if !is_extensible(rt, items) {
        return Ok(Err("Attempted to assign to readonly property."));
    }
    let receiver = items.value(rt);
    let mut next = proto;
    for _ in 0..MAX_CHAIN {
        if next == receiver {
            return Ok(Err("Cyclic __proto__ value"));
        }
        if !super::is_js_object(next) {
            break;
        }
        next = properties::object_prototype(rt, next)?;
    }
    rooted(rt, 1, |rt, roots| {
        roots.set(0, proto);
        let storage = storage_or_create(rt, items)?;
        properties::override_prototype(rt, storage, proto)?;
        Ok(Ok(()))
    })
}

/// The element index named by a property key.
fn index_of(key: Value) -> Option<usize> {
    Gc::<Str>::exact(key).and_then(property_index).map(|index| index as usize)
}

fn is_length(key: Value) -> bool {
    Gc::<Str>::exact(key).is_some_and(|text| str_is(text, "length"))
}

fn index_key(rt: &mut Rt, index: usize) -> PyResult<Value> {
    integer_to_string(rt, i64::try_from(index).unwrap_or(i64::MAX))
}

fn length_writable(rt: &mut Rt, storage: Option<Gc<Dict>>) -> PyResult<bool> {
    let Some(storage) = storage else { return Ok(true) };
    let key = name(rt, "length")?;
    Ok(properties::own(rt, storage, key)?.is_none_or(Property::writable))
}

fn extensible(rt: &Rt, items: Gc<List>) -> bool {
    storage(items).is_none_or(|storage| properties::extensible(rt, storage))
}

/// The element indices that have attribute overrides, ascending.
fn override_indices(storage: Gc<Dict>) -> Vec<usize> {
    let mut indices = Vec::new();
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(storage, &mut cursor) {
        if let Some(index) = index_of(key) {
            indices.push(index);
        }
    }
    indices.sort_unstable();
    indices
}

/// Recomputes the list's lock bit from its property dict.
fn refresh_lock(rt: &mut Rt, items: Gc<List>) -> PyResult<()> {
    let locked = match storage(items) {
        None => false,
        Some(storage) => {
            !properties::extensible(rt, storage)
                || !length_writable(rt, Some(storage))?
                || !override_indices(storage).is_empty()
        }
    };
    list::set_js_locked(items, locked);
    Ok(())
}

/// Removes an element's attribute override.
fn drop_override(rt: &mut Rt, storage: Gc<Dict>, key: Value) -> PyResult<()> {
    if dict::lookup(rt, storage, key)?.is_some() {
        dict::delitem(rt, storage, key)?;
    }
    properties::forget(rt, storage, key)
}

/// An own named property or element override (not `length`), read with `receiver`.
/// Elements present in the list are the caller's.
///
/// # Errors
/// A getter's exception.
pub(super) fn get_own(rt: &mut Rt, items: Gc<List>, key: Value, receiver: Value) -> PyResult<Option<Value>> {
    let Some(storage) = storage(items) else { return Ok(None) };
    if is_length(key) {
        return Ok(None);
    }
    match properties::own(rt, storage, key)? {
        Some(property) => property.read(rt, receiver).map(Some),
        None => Ok(None),
    }
}

/// Whether `key` (not an element present in the list) is an own property.
///
/// # Errors
/// Lookup failures.
pub(super) fn has_own(rt: &mut Rt, items: Gc<List>, key: Value) -> PyResult<bool> {
    let Some(storage) = storage(items) else { return Ok(false) };
    Ok(!is_length(key) && properties::own(rt, storage, key)?.is_some())
}

/// `[[GetOwnProperty]]` of any key, including `length` and the elements.
///
/// # Errors
/// Lookup failures.
pub(super) fn reflect_own(rt: &mut Rt, items: Gc<List>, key: Value) -> PyResult<Option<Property>> {
    let storage = storage(items);
    if is_length(key) {
        let length = int_value(i64::try_from(list::len(items)).unwrap_or(i64::MAX));
        let writable = length_writable(rt, storage)?;
        return Ok(Some(Property::data(length, writable, false, false)));
    }
    let found = match storage {
        Some(storage) => properties::own(rt, storage, key)?,
        None => None,
    };
    let Some(index) = index_of(key) else { return Ok(found) };
    let present = list::has_own_index(items, index);
    Ok(match found {
        Some(property) if property.accessor() => Some(property),
        Some(property) if present => Some(Property::data(
            list::item_at(items, index).expect("own element"),
            property.writable(),
            property.enumerable(),
            property.configurable(),
        )),
        _ if present => Some(Property::data(list::item_at(items, index).expect("own element"), true, true, true)),
        _ => None,
    })
}

/// The `[[Set]]` of a key other than `length` on an array (strict: failures throw).
///
/// # Errors
/// `TypeError` for a read-only or getter-only target or a non-extensible array; a setter's
/// exception.
pub(super) fn set(rt: &mut Rt, items: Gc<List>, key: Value, value: Value) -> PyResult<()> {
    if is_length(key) {
        return set_length(rt, items, value);
    }
    let storage = storage(items);
    let receiver = items.value(rt);
    if let Some(storage) = storage
        && let Some(property) = properties::own(rt, storage, key)?
    {
        return assign(rt, items, storage, key, property, receiver, value);
    }
    if let Some(index) = index_of(key) {
        if list::has_own_index(items, index) {
            return set_index(rt, items, index, value);
        }
        if inherited_setter(rt, items, key, receiver, value)? {
            return Ok(());
        }
        if !extensible(rt, items) || (index >= list::len(items) && !length_writable(rt, storage)?) {
            return Err(type_error(rt, format_args!("Cannot add property {index}, object is not extensible")));
        }
        return set_index(rt, items, index, value);
    }
    if inherited_setter(rt, items, key, receiver, value)? {
        return Ok(());
    }
    let storage = rooted(rt, 2, |rt, roots| {
        roots.set(0, key);
        roots.set(1, value);
        storage_or_create(rt, items)
    })?;
    properties::define_data(rt, storage, key, value)
}

/// Stores into an existing own property described by `property`.
fn assign(
    rt: &mut Rt,
    items: Gc<List>,
    storage: Gc<Dict>,
    key: Value,
    property: Property,
    receiver: Value,
    value: Value,
) -> PyResult<()> {
    if property.accessor() {
        if property.setter().is_undefined() {
            return Err(type_error(rt, "Cannot set a property which has only a getter"));
        }
        return call_this(rt, property.setter(), receiver, &[value]).map(drop);
    }
    if !property.writable() {
        let shown = Gc::<Str>::exact(key).map_or_else(|| "Symbol()".to_owned(), rust_text);
        return Err(type_error(rt, format_args!("Cannot assign to read only property '{shown}' of object")));
    }
    match index_of(key) {
        Some(index) => set_index(rt, items, index, value),
        None => properties::set(rt, storage, key, value),
    }
}

/// Runs a setter found on the array's prototype chain (a subclass's prototype views
/// included), or rejects a read-only inherited data property; `false` when the assignment
/// defines an own property.
fn inherited_setter(rt: &mut Rt, items: Gc<List>, key: Value, receiver: Value, value: Value) -> PyResult<bool> {
    // The array's actual `[[Prototype]]`: an override, a class's prototype view or
    // `Array.prototype`, then whatever objects follow it.
    let mut current = array_prototype(rt, items)?;
    for _ in 0..MAX_CHAIN {
        if current.is_none() || current.is_undefined() {
            return Ok(false);
        }
        if super::proxy::is_proxy(rt, current) {
            // The proxy's `[[Set]]` (its trap, or the target's) finishes the assignment.
            if !super::proxy::set(rt, current, key, value, receiver)? {
                return Err(type_error(rt, "Cannot assign to read only property of object"));
            }
            return Ok(true);
        }
        if let Some(property) = properties::reflect_own(rt, current, key)? {
            if property.accessor() {
                if property.setter().is_undefined() {
                    return Err(type_error(rt, "Cannot set a property which has only a getter"));
                }
                call_this(rt, property.setter(), receiver, &[value])?;
                return Ok(true);
            }
            if !property.writable() {
                return Err(type_error(rt, "Cannot assign to read only property of object"));
            }
            return Ok(false);
        }
        current = properties::object_prototype(rt, current)?;
    }
    Ok(false)
}

/// `array.length = value`: `ArraySetLength` through `[[Set]]`.
///
/// # Errors
/// `RangeError` for an invalid length, `TypeError` when the length is read-only or a
/// non-configurable element stops the truncation.
pub(super) fn set_length(rt: &mut Rt, items: Gc<List>, value: Value) -> PyResult<()> {
    let length = to_length(rt, value)?;
    let storage = storage(items);
    if !length_writable(rt, storage)? {
        return Err(type_error(rt, "Cannot assign to read only property 'length' of object '[object Array]'"));
    }
    truncate(rt, items, length)
}

/// `ToUint32(value)` that must equal `ToNumber(value)`.
fn to_length(rt: &mut Rt, value: Value) -> PyResult<usize> {
    let length = js_to_number(rt, value)?;
    if !(length >= 0.0 && length.fract() == 0.0 && length < 4_294_967_296.0) {
        return Err(range_error(rt, "Invalid array length"));
    }
    Ok(length as usize)
}

/// Sets the length, deleting elements from the end; a non-configurable element stops the
/// deletion just above it and raises `TypeError`.
fn truncate(rt: &mut Rt, items: Gc<List>, length: usize) -> PyResult<()> {
    match shrink(rt, items, length)? {
        Some(index) => Err(type_error(rt, format_args!("Cannot delete property '{index}' of [object Array]"))),
        None => Ok(()),
    }
}

/// Sets the length, deleting elements from the end down to a non-configurable element,
/// whose index is returned.
fn shrink(rt: &mut Rt, items: Gc<List>, length: usize) -> PyResult<Option<usize>> {
    let Some(storage) = storage(items) else { return resize_list(rt, items, length).map(|()| None) };
    if length >= list::len(items) {
        return resize_list(rt, items, length).map(|()| None);
    }
    let mut stop = None;
    for index in override_indices(storage).into_iter().rev() {
        if index < length {
            break;
        }
        let key = index_key(rt, index)?;
        let property = properties::own(rt, storage, key)?.expect("an override");
        if !property.configurable() {
            stop = Some(index);
            break;
        }
        drop_override(rt, storage, key)?;
    }
    let kept = stop.map_or(length, |index| index + 1);
    if kept < list::len(items) {
        resize_list(rt, items, kept)?;
    }
    refresh_lock(rt, items)?;
    Ok(stop)
}

/// `[[Delete]]` of a key; `false` for a non-configurable property (strict callers throw).
///
/// # Errors
/// Allocation failures.
pub(super) fn delete(rt: &mut Rt, items: Gc<List>, key: Value) -> PyResult<bool> {
    if is_length(key) {
        return Ok(false);
    }
    let storage = storage(items);
    if let Some(storage) = storage
        && let Some(property) = properties::own(rt, storage, key)?
    {
        if !property.configurable() {
            return Ok(false);
        }
        drop_override(rt, storage, key)?;
    }
    if let Some(index) = index_of(key) {
        list::delete_js_index(rt, items, index)?;
    }
    if storage.is_some() {
        refresh_lock(rt, items)?;
    }
    Ok(true)
}

/// The array exotic `[[DefineOwnProperty]]`: `ValidateAndApplyPropertyDescriptor` with the
/// rules for `length` and the elements, reporting a refusal.
///
/// # Errors
/// `RangeError` for an invalid length; allocation failures.
pub(super) fn define_own(rt: &mut Rt, items: Gc<List>, key: Value, requested: &Descriptor) -> PyResult<Outcome> {
    rooted(rt, 1, |rt, roots| {
        roots.set(0, key);
        let storage = storage_or_create(rt, items)?;
        if is_length(key) {
            return define_length(rt, items, storage, key, requested);
        }
        let Some(index) = index_of(key) else {
            return properties::define_checked(rt, storage, key, requested);
        };
        let current = reflect_own(rt, items, key)?;
        match current {
            // The validation sees the element's current descriptor through the dict.
            Some(property) => properties::save(rt, storage, key, property)?,
            None if index >= list::len(items) && !length_writable(rt, Some(storage))? => {
                return Ok(Err("Cannot define an element past a read-only length"));
            }
            None => {}
        }
        let outcome = properties::define_checked(rt, storage, key, requested)?;
        match (outcome, properties::own(rt, storage, key)?) {
            (Ok(()), Some(property)) if property.accessor() => {
                if index >= list::len(items) {
                    resize_list(rt, items, index + 1)?;
                }
                list::delete_js_index(rt, items, index)?;
            }
            (Ok(()), Some(property)) => {
                set_index(rt, items, index, property.value())?;
                if is_default(property) {
                    drop_override(rt, storage, key)?;
                }
            }
            // A refusal leaves the element as it was: drop a default copy made above.
            (Err(_), Some(property)) if !property.accessor() && is_default(property) => {
                drop_override(rt, storage, key)?;
            }
            _ => {}
        }
        refresh_lock(rt, items)?;
        Ok(outcome)
    })
}

fn is_default(property: Property) -> bool {
    !property.accessor() && property.writable() && property.enumerable() && property.configurable()
}

/// `ArraySetLength` through `[[DefineOwnProperty]]` of `length`.
fn define_length(rt: &mut Rt, items: Gc<List>, storage: Gc<Dict>, key: Value, requested: &Descriptor) -> PyResult<Outcome> {
    let old = list::len(items);
    let writable = length_writable(rt, Some(storage))?;
    let current = Property::data(int_value(i64::try_from(old).unwrap_or(i64::MAX)), writable, false, false);
    properties::save(rt, storage, key, current)?;
    let outcome = properties::define_checked(rt, storage, key, requested)?;
    let result = properties::own(rt, storage, key)?.expect("the length entry");
    // Only the read-only attribute stays in the dict; the length is the list's.
    let keep = |rt: &mut Rt, writable: bool| -> PyResult<()> {
        if writable {
            drop_override(rt, storage, key)
        } else {
            properties::save(rt, storage, key, Property::data(Value::UNDEFINED, false, false, false))
        }
    };
    if outcome.is_err() {
        keep(rt, writable)?;
        return Ok(outcome);
    }
    let length = match to_length(rt, result.value()) {
        Ok(length) => length,
        Err(error) => {
            keep(rt, writable)?;
            return Err(error);
        }
    };
    // The length changes before it becomes read-only.
    if writable {
        drop_override(rt, storage, key)?;
    }
    let truncated = if length == old { Ok(None) } else { shrink(rt, items, length) };
    keep(rt, result.writable())?;
    refresh_lock(rt, items)?;
    Ok(match truncated? {
        Some(_) => Err("Cannot delete a non-configurable element"),
        None => Ok(()),
    })
}

/// Appends the own keys in JS order: the element indices ascending, then (unless
/// `enumerable_only`) `length`, then the named string keys in insertion order.
///
/// # Errors
/// Allocation failures.
pub(super) fn append_own_keys(rt: &mut Rt, items: Gc<List>, out: Gc<List>, enumerable_only: bool) -> PyResult<()> {
    let storage = storage(items);
    let mut indices: Vec<usize> = (0..list::len(items)).filter(|&i| list::has_own_index(items, i)).collect();
    if let Some(storage) = storage {
        let overrides = override_indices(storage);
        indices.extend(overrides.iter().copied().filter(|&i| !list::has_own_index(items, i)));
        indices.sort_unstable();
    }
    for index in indices {
        let key = index_key(rt, index)?;
        if enumerable_only
            && let Some(storage) = storage
            && properties::own(rt, storage, key)?.is_some_and(|property| !property.enumerable())
        {
            continue;
        }
        list::append(rt, out, key)?;
    }
    if !enumerable_only {
        let key = name(rt, "length")?;
        list::append(rt, out, key)?;
    }
    let Some(storage) = storage else { return Ok(()) };
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(storage, &mut cursor) {
        if !key.is_str() || index_of(key).is_some() || is_length(key) {
            continue;
        }
        if enumerable_only && !properties::own(rt, storage, key)?.is_some_and(Property::enumerable) {
            continue;
        }
        list::append(rt, out, key)?;
    }
    Ok(())
}

/// Appends the own symbol keys in insertion order.
///
/// # Errors
/// Allocation failures.
pub(super) fn append_own_symbols(rt: &mut Rt, items: Gc<List>, out: Gc<List>) -> PyResult<()> {
    let Some(storage) = storage(items) else { return Ok(()) };
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(storage, &mut cursor) {
        if super::symbols::is_symbol(rt, key) {
            list::append(rt, out, key)?;
        }
    }
    Ok(())
}

/// `CreateDataProperty(array, key, value)` for a builtin building a fresh array.
///
/// # Errors
/// Allocation failures.
pub(super) fn define_data(rt: &mut Rt, items: Gc<List>, key: &'static str, value: Value) -> PyResult<()> {
    rooted(rt, 1, |rt, roots| {
        roots.set(0, value);
        let storage = storage_or_create(rt, items)?;
        let key = name(rt, key)?;
        properties::define_data(rt, storage, key, roots[0])
    })
}

/// `Object.preventExtensions(array)`.
///
/// # Errors
/// Allocation failures.
pub(super) fn prevent_extensions(rt: &mut Rt, items: Gc<List>) -> PyResult<()> {
    let storage = storage_or_create(rt, items)?;
    properties::prevent_extensions(rt, storage)?;
    list::set_js_locked(items, true);
    Ok(())
}

/// `Object.seal(array)` / `Object.freeze(array)`.
///
/// # Errors
/// Allocation failures.
pub(super) fn integrity(rt: &mut Rt, items: Gc<List>, freeze: bool) -> PyResult<()> {
    let storage = storage_or_create(rt, items)?;
    // Every element gets an override entry so the dict-wide seal covers it.
    for index in 0..list::len(items) {
        if !list::has_own_index(items, index) {
            continue;
        }
        let key = index_key(rt, index)?;
        if properties::own(rt, storage, key)?.is_none() {
            let value = list::item_at(items, index).expect("own element");
            let attributes = Attributes { writable: true, enumerable: true, configurable: true };
            properties::install_data(rt, storage, key, value, attributes)?;
        }
    }
    let length = name(rt, "length")?;
    let writable = length_writable(rt, Some(storage))?;
    properties::save(rt, storage, length, Property::data(Value::UNDEFINED, writable, false, false))?;
    properties::seal(rt, storage, freeze)?;
    if length_writable(rt, Some(storage))? {
        drop_override(rt, storage, length)?;
    }
    list::set_js_locked(items, true);
    Ok(())
}

/// `Object.isSealed(array)` / `Object.isFrozen(array)`.
///
/// # Errors
/// Lookup failures.
pub(super) fn test_integrity(rt: &mut Rt, items: Gc<List>, frozen: bool) -> PyResult<bool> {
    let Some(storage) = storage(items) else { return Ok(false) };
    if properties::extensible(rt, storage) || (frozen && length_writable(rt, Some(storage))?) {
        return Ok(false);
    }
    for index in 0..list::len(items) {
        if !list::has_own_index(items, index) {
            continue;
        }
        let key = index_key(rt, index)?;
        if properties::own(rt, storage, key)?.is_none() {
            return Ok(false);
        }
    }
    properties::sealed(rt, storage, frozen)
}

/// `Object.isExtensible(array)`.
pub(super) fn is_extensible(rt: &Rt, items: Gc<List>) -> bool {
    extensible(rt, items)
}

/// The template object of a tagged template: a frozen array of the cooked strings
/// (`undefined` for an invalid escape) whose non-enumerable, read-only `raw` property is a
/// frozen array of the raw strings.
///
/// # Errors
/// Allocation failures.
pub(super) fn template_object(rt: &mut Rt, cooked: Gc<Tuple>, raw: Gc<Tuple>) -> PyResult<Value> {
    let raw_strings = list::from_slice(rt, tuple::as_slice(&raw))?;
    rooted(rt, 2, |rt, roots| {
        roots.set(0, raw_strings);
        let raw_list = Gc::<List>::exact(raw_strings).expect("a fresh list");
        integrity(rt, raw_list, true)?;
        let strings = list::from_slice(rt, tuple::as_slice(&cooked))?;
        roots.set(1, strings);
        let strings_list = Gc::<List>::exact(strings).expect("a fresh list");
        for index in 0..list::len(strings_list) {
            if list::item_at(strings_list, index).is_some_and(|value| value.is_none()) {
                set_index(rt, strings_list, index, Value::UNDEFINED)?;
            }
        }
        let storage = storage_or_create(rt, strings_list)?;
        let key = name(rt, "raw")?;
        let attributes = Attributes { writable: false, enumerable: false, configurable: false };
        properties::install_data(rt, storage, key, raw_strings, attributes)?;
        integrity(rt, strings_list, true)?;
        Ok(strings)
    })
}

// ---------------------------------------------------------------------------------------
// The mutating `Array.prototype` methods of locked arrays, following the specification's
// property operations (each step can throw for a read-only or non-configurable property).
// ---------------------------------------------------------------------------------------

/// `HasProperty` and `Get` of element `index`.
fn element(rt: &mut Rt, items: Gc<List>, index: usize) -> PyResult<Option<Value>> {
    super::ops_helpers::lookup_array_index(rt, items, index)
}

fn set_element(rt: &mut Rt, items: Gc<List>, index: usize, value: Value) -> PyResult<()> {
    rooted(rt, 1, |rt, roots| {
        roots.set(0, value);
        let key = index_key(rt, index)?;
        set(rt, items, key, roots[0])
    })
}

fn delete_element(rt: &mut Rt, items: Gc<List>, index: usize) -> PyResult<()> {
    let key = index_key(rt, index)?;
    if delete(rt, items, key)? {
        Ok(())
    } else {
        Err(type_error(rt, format_args!("Cannot delete property '{index}' of [object Array]")))
    }
}

fn set_length_index(rt: &mut Rt, items: Gc<List>, length: usize) -> PyResult<()> {
    set_length(rt, items, int_value(i64::try_from(length).unwrap_or(i64::MAX)))
}

/// Moves `count` elements from `from` to `to` (`Set` or `DeletePropertyOrThrow` each),
/// iterating downward when `backward`.
fn move_elements(rt: &mut Rt, items: Gc<List>, from: usize, to: usize, count: usize, backward: bool) -> PyResult<()> {
    let step = |rt: &mut Rt, offset: usize| -> PyResult<()> {
        match element(rt, items, from + offset)? {
            Some(value) => set_element(rt, items, to + offset, value),
            None => delete_element(rt, items, to + offset),
        }
    };
    if backward {
        for offset in (0..count).rev() {
            step(rt, offset)?;
        }
    } else {
        for offset in 0..count {
            step(rt, offset)?;
        }
    }
    Ok(())
}

/// `push` on a locked array.
///
/// # Errors
/// `TypeError` when the array cannot grow.
pub(super) fn locked_push(rt: &mut Rt, items: Gc<List>, values: &[Value]) -> PyResult<usize> {
    let length = list::len(items);
    for (offset, &value) in values.iter().enumerate() {
        set_element(rt, items, length + offset, value)?;
    }
    set_length_index(rt, items, length + values.len())?;
    Ok(length + values.len())
}

/// `pop` on a locked array.
///
/// # Errors
/// `TypeError` for a non-configurable last element or a read-only length.
pub(super) fn locked_pop(rt: &mut Rt, items: Gc<List>) -> PyResult<Value> {
    let length = list::len(items);
    if length == 0 {
        set_length_index(rt, items, 0)?;
        return Ok(Value::UNDEFINED);
    }
    let last = element(rt, items, length - 1)?.unwrap_or(Value::UNDEFINED);
    rooted(rt, 1, |rt, roots| {
        roots.set(0, last);
        delete_element(rt, items, length - 1)?;
        set_length_index(rt, items, length - 1)?;
        Ok(roots[0])
    })
}

/// `shift` on a locked array.
///
/// # Errors
/// `TypeError` for a read-only or non-configurable element or length.
pub(super) fn locked_shift(rt: &mut Rt, items: Gc<List>) -> PyResult<Value> {
    let length = list::len(items);
    if length == 0 {
        set_length_index(rt, items, 0)?;
        return Ok(Value::UNDEFINED);
    }
    let first = element(rt, items, 0)?.unwrap_or(Value::UNDEFINED);
    rooted(rt, 1, |rt, roots| {
        roots.set(0, first);
        move_elements(rt, items, 1, 0, length - 1, false)?;
        delete_element(rt, items, length - 1)?;
        set_length_index(rt, items, length - 1)?;
        Ok(roots[0])
    })
}

/// `unshift` on a locked array.
///
/// # Errors
/// `TypeError` for a read-only or non-configurable element or length.
pub(super) fn locked_unshift(rt: &mut Rt, items: Gc<List>, values: &[Value]) -> PyResult<usize> {
    let length = list::len(items);
    if !values.is_empty() {
        move_elements(rt, items, 0, values.len(), length, true)?;
        for (offset, &value) in values.iter().enumerate() {
            set_element(rt, items, offset, value)?;
        }
    }
    set_length_index(rt, items, length + values.len())?;
    Ok(length + values.len())
}

/// The element-moving part of `splice` on a locked array, after the removed elements were
/// copied: replaces `delete` elements at `start` with `inserted`.
///
/// # Errors
/// `TypeError` for a read-only or non-configurable element or length.
pub(super) fn locked_splice(rt: &mut Rt, items: Gc<List>, start: usize, delete: usize, inserted: &[Value]) -> PyResult<()> {
    let length = list::len(items);
    let tail = length - start - delete;
    if inserted.len() < delete {
        move_elements(rt, items, start + delete, start + inserted.len(), tail, false)?;
        for index in (length - delete + inserted.len()..length).rev() {
            delete_element(rt, items, index)?;
        }
    } else if inserted.len() > delete {
        move_elements(rt, items, start + delete, start + inserted.len(), tail, true)?;
    }
    for (offset, &value) in inserted.iter().enumerate() {
        set_element(rt, items, start + offset, value)?;
    }
    set_length_index(rt, items, length - delete + inserted.len())
}

/// Writes `values` over elements `start..` of a locked array (`fill`, `reverse`, `sort`,
/// `copyWithin`): `Set` for a value, `DeletePropertyOrThrow` for a hole.
///
/// # Errors
/// `TypeError` for a read-only or non-configurable element.
pub(super) fn locked_write(rt: &mut Rt, items: Gc<List>, start: usize, values: &[Option<Value>]) -> PyResult<()> {
    for (offset, value) in values.iter().enumerate() {
        match *value {
            Some(value) => set_element(rt, items, start + offset, value)?,
            None => delete_element(rt, items, start + offset)?,
        }
    }
    Ok(())
}

/// Element `index` of a locked array as `HasProperty`/`Get` see it.
///
/// # Errors
/// A getter's exception.
pub(super) fn locked_element(rt: &mut Rt, items: Gc<List>, index: usize) -> PyResult<Option<Value>> {
    element(rt, items, index)
}

/// Assigns or deletes the array's own `Symbol.iterator` property.
///
/// # Errors
/// `TypeError` for a read-only or non-configurable property or a non-extensible array.
pub(super) fn set_symbol_iterator(rt: &mut Rt, items: Gc<List>, value: Option<Value>) -> PyResult<()> {
    let key = super::symbols::iterator(rt, false);
    match value {
        Some(value) => set(rt, items, key, value),
        None => {
            if delete(rt, items, key)? {
                Ok(())
            } else {
                Err(type_error(rt, "Cannot delete property 'Symbol(Symbol.iterator)' of [object Array]"))
            }
        }
    }
}
