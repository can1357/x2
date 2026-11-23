//! The JS property protocol of typed arrays (integer-indexed exotic objects) and the
//! allocation-free Number element access compiled code uses. The arrays themselves (storage
//! shared through `ArrayBuffer`, every element kind, subclasses, the constructors and the
//! prototype methods) live in [`super::buffers`]; this module adds no second family.
//!
//! Every typed array, subclass instances included, answers numeric keys from its elements
//! and never from the prototype chain. Exact builtin instances have no `__dict__`: their
//! ordinary named own properties are expandos in the payload, read after the live
//! `length`/`byteLength`/`byteOffset` and before `Kind.prototype`. Other named keys take the
//! ordinary property path.

use abi::{Value, rooted};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::typeobj::Type;
use objects::{Gc, PyResult, Rt};

use super::buffers::{
    ElemKind, JsTypedArray, builtin_prototype, construct_builtin, is_builtin_instance,
    typed_array as payload,
};
use super::ops_helpers::{
    get_ordinary_prop, integer_to_string, js_to_string, number_of, number_text, set_ordinary_prop,
};
use super::{int_value, str_is, symbols};

/// A Number typed array view, borrowed from a rooted receiver. Nothing here allocates or
/// calls guest code; every access re-reads the live span, so a detached or shrunk buffer
/// reads `undefined` and drops stores.
#[derive(Clone, Copy)]
pub struct TypedArray<'a>(&'a JsTypedArray);

impl TypedArray<'_> {
    /// The element kind; never a BigInt kind.
    #[inline]
    pub fn kind(self) -> ElemKind {
        self.0.kind()
    }

    /// The current element count: 0 once detached or out of bounds, the live count of a
    /// length-tracking view. It changes whenever guest code detaches or resizes the buffer.
    #[inline]
    pub fn len(self) -> usize {
        self.0.length()
    }

    /// Whether the view currently has no elements.
    #[inline]
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// Whether JS writes raise; [`Self::store_number`] refuses them.
    #[inline]
    pub fn is_readonly(self) -> bool {
        self.0.is_readonly()
    }

    /// Loads a JS Number, or `undefined` past the end.
    #[inline]
    pub fn load(self, index: usize) -> Value {
        self.0.number_at(index)
    }

    /// Applies the element's numeric conversion and stores in bounds only. `false`, with
    /// nothing written, for a readonly view: the caller must leave the fast path so the
    /// generic store raises the `TypeError`.
    #[inline]
    #[must_use]
    pub fn store_number(self, index: usize, number: f64) -> bool {
        self.0.store_number(index, number)
    }
}

/// Guards the native payload and a Number kind only. For use after an existing exact-class
/// guard (the class fixes the kind); ordinary JS dispatch should use [`exact`] instead.
#[inline]
pub fn storage_view(value: &Value) -> Option<TypedArray<'_>> {
    payload(value).filter(|array| !array.kind().is_bigint()).map(TypedArray)
}

/// The Number view of an instance of exactly a builtin Number typed array constructor (not a
/// subclass, not a BigInt kind).
#[inline]
pub fn exact<'a>(rt: &Rt, value: &'a Value) -> Option<TypedArray<'a>> {
    let array = payload(value)?;
    (!array.kind().is_bigint() && is_builtin_instance(rt, *value, array)).then_some(TypedArray(array))
}

/// Callback-free `ToNumber` for the immediate JS inputs a trace can guard.
#[inline]
pub fn number_no_callback(value: Value) -> Option<f64> {
    if let Some(number) = number_of(value) {
        Some(number)
    } else if value.is_bool() {
        Some(f64::from(u8::from(value.as_bool())))
    } else if value.is_none() {
        Some(0.0)
    } else if value.is_undefined() {
        Some(f64::NAN)
    } else {
        None
    }
}

fn index_of(number: f64) -> Option<usize> {
    (number >= 0.0 && number < usize::MAX as f64 && number.trunc() == number)
        .then_some(number as usize)
}

/// Classifies a Number property key without conversion callbacks. The outer `None` is a
/// non-Number key; the inner `None` is a numeric key that cannot be a valid index.
/// Numeric `-0` first converts to the property name `"0"`, unlike a literal `"-0"` key.
#[inline]
pub fn numeric_index(value: Value) -> Option<Option<usize>> {
    if value.is_int() {
        return Some(usize::try_from(value.as_int()).ok());
    }
    value.is_float().then(|| index_of(value.as_f64()))
}

/// CanonicalNumericIndexString; noncanonical spellings are ordinary named properties.
fn string_index(value: Value) -> Option<Option<usize>> {
    let text = Gc::<Str>::exact(value)?;
    // The shortest decimal representation of any Number needs fewer than 32 characters.
    let mut ascii = [0_u8; 32];
    let len = string::len(text);
    if len == 0 || len > ascii.len() {
        return None;
    }
    for (dst, cp) in ascii.iter_mut().zip(string::code_points(text)) {
        *dst = u8::try_from(cp).ok()?;
    }
    let bytes = &ascii[..len];
    if bytes == b"-0" {
        return Some(None);
    }
    if !matches!(bytes[0], b'0'..=b'9' | b'-' | b'I' | b'N') {
        return None;
    }
    if bytes[0].is_ascii_digit() && (bytes[0] != b'0' || len == 1) && len <= 15 {
        let mut index = 0_u64;
        if bytes.iter().all(|&byte| {
            if byte.is_ascii_digit() {
                index = index * 10 + u64::from(byte - b'0');
                true
            } else {
                false
            }
        }) {
            return Some(usize::try_from(index).ok());
        }
    }
    let text = core::str::from_utf8(bytes).ok()?;
    let number = text.parse::<f64>().ok()?;
    (number_text(number, &mut [0; 64]) == text).then(|| index_of(number))
}

enum Property {
    /// A canonical numeric key; `None` when it is no valid integer index.
    Index(Option<usize>),
    /// An ordinary property name (a string).
    Named(Value),
}

/// `ToPropertyKey` and the numeric classification, converting at most once. `None` for
/// Symbols, which take the callers' own paths.
fn property(rt: &mut Rt, key: Value) -> PyResult<Option<Property>> {
    if let Some(index) = numeric_index(key) {
        return Ok(Some(Property::Index(index)));
    }
    if symbols::is_symbol(rt, key) {
        return Ok(None);
    }
    let key = if key.is_str() { key } else { js_to_string(rt, key)? };
    Ok(Some(match string_index(key) {
        Some(index) => Property::Index(index),
        None => Property::Named(key),
    }))
}

/// The accessors on `%TypedArray%.prototype` and the read-only `BYTES_PER_ELEMENT`: writes
/// through an exact instance are ignored rather than shadowing them with expandos.
fn is_fixed_name(text: Gc<Str>) -> bool {
    ["length", "byteLength", "byteOffset", "buffer", "BYTES_PER_ELEMENT"].iter().any(|name| str_is(text, name))
}

fn metadata(array: &JsTypedArray, key: Value) -> Option<Value> {
    let text = Gc::<Str>::exact(key)?;
    if str_is(text, "length") {
        Some(int_value(array.length() as i64))
    } else if str_is(text, "byteLength") {
        Some(int_value((array.length() << array.kind().shift()) as i64))
    } else if str_is(text, "byteOffset") {
        Some(int_value(array.byte_offset() as i64))
    } else {
        None
    }
}

/// A named property an exact builtin instance resolves before the ordinary path: the live
/// metadata, an expando, or an own entry of `Kind.prototype`. `prototype` itself is no
/// instance property even though the class namespace holds it.
fn exact_named(rt: &mut Rt, array: &JsTypedArray, key: Value) -> PyResult<Option<Value>> {
    if let Some(value) = metadata(array, key) {
        return Ok(Some(value));
    }
    if let Some(storage) = array.expandos()
        && let Some(value) = dict::lookup(rt, storage, key)?
    {
        return Ok(Some(value));
    }
    if Gc::<Str>::exact(key).is_some_and(|text| str_is(text, "prototype")) {
        return Ok(Some(Value::UNDEFINED));
    }
    match builtin_prototype(rt, array.kind())? {
        Some(proto) => dict::lookup(rt, proto, key),
        None => Ok(None),
    }
}

/// `receiver[key]` for any typed array: elements for numeric keys (`undefined` out of
/// bounds, never the prototype chain), the exact-instance named properties, else the
/// ordinary named lookup. `None` for other receivers and for Symbol keys.
///
/// # Errors
/// Key conversion and lookup errors; allocation failures of BigInt elements.
pub(super) fn get_property(rt: &mut Rt, receiver: Value, key: Value) -> PyResult<Option<Value>> {
    let Some(array) = payload(&receiver) else { return Ok(None) };
    let Some(key) = property(rt, key)? else { return Ok(None) };
    let key = match key {
        Property::Index(Some(index)) => return array.get(rt, index).map(Some),
        Property::Index(None) => return Ok(Some(Value::UNDEFINED)),
        Property::Named(key) => key,
    };
    if is_builtin_instance(rt, receiver, array)
        && let Some(value) = exact_named(rt, array, key)?
    {
        return Ok(Some(value));
    }
    get_ordinary_prop(rt, receiver, key).map(Some)
}

/// `receiver[key] = value` for any typed array; `false` for other receivers and for Symbol
/// keys. Even invalid numeric indices perform the element conversion before declining the
/// store, so errors and coercion side effects are preserved.
///
/// # Errors
/// Conversion and store errors; `TypeError` for an element store into a readonly buffer.
pub(super) fn set_property(rt: &mut Rt, receiver: Value, key: Value, value: Value) -> PyResult<bool> {
    let Some(array) = payload(&receiver) else { return Ok(false) };
    let Some(key) = property(rt, key)? else { return Ok(false) };
    let key = match key {
        Property::Index(index) => {
            array.set_key(rt, index, value)?;
            return Ok(true);
        }
        Property::Named(key) => key,
    };
    if !is_builtin_instance(rt, receiver, array) {
        set_ordinary_prop(rt, receiver, key, value)?;
        return Ok(true);
    }
    if Gc::<Str>::exact(key).is_some_and(is_fixed_name) {
        return Ok(true);
    }
    if let Some(storage) = array.expandos() {
        dict::setitem(rt, storage, key, value)?;
        return Ok(true);
    }
    rooted(rt, 3, |rt, roots| {
        roots.set(0, receiver);
        roots.set(1, key);
        roots.set(2, value);
        let storage = dict::new(rt)?;
        let storage = Gc::<Dict>::exact(storage).expect("fresh expando dictionary");
        array.set_expandos(rt, receiver, storage);
        dict::setitem(rt, storage, key, value)
    })?;
    Ok(true)
}

/// `key in receiver` (`own` false) or `HasOwnProperty` for any typed array. `None` for other
/// receivers, Symbol keys, and string names left to the ordinary path.
///
/// # Errors
/// Key conversion and lookup errors.
pub(super) fn has_property(rt: &mut Rt, receiver: Value, key: Value, own: bool) -> PyResult<Option<bool>> {
    let Some(array) = payload(&receiver) else { return Ok(None) };
    let converted = !key.is_str();
    let Some(key) = property(rt, key)? else { return Ok(None) };
    let key = match key {
        Property::Index(index) => return Ok(Some(index.is_some_and(|index| index < array.length()))),
        Property::Named(key) => key,
    };
    if is_builtin_instance(rt, receiver, array) {
        if let Some(storage) = array.expandos()
            && dict::contains(rt, storage, key)?
        {
            return Ok(Some(true));
        }
        if own {
            return Ok(Some(false));
        }
        if metadata(array, key).is_some() {
            return Ok(Some(true));
        }
        if Gc::<Str>::exact(key).is_some_and(|text| str_is(text, "prototype")) {
            return Ok(Some(false));
        }
        if let Some(proto) = builtin_prototype(rt, array.kind())?
            && dict::contains(rt, proto, key)?
        {
            return Ok(Some(true));
        }
    }
    if !converted {
        return Ok(None);
    }
    // Answer for the converted name here: the caller would convert the key again.
    let found = if own {
        super::protos::has_own(rt, receiver, key)?
    } else {
        super::ops_helpers::has_property(rt, receiver, key)?
    };
    Ok(Some(found))
}

/// `delete receiver[key]` for any typed array: elements are not configurable, invalid and
/// out-of-bounds indices delete trivially, expandos of exact instances are removed. `None`
/// for other receivers, Symbol keys, and string names left to the ordinary path.
///
/// # Errors
/// Key conversion and deletion errors.
pub(super) fn delete_property(rt: &mut Rt, receiver: Value, key: Value) -> PyResult<Option<bool>> {
    let Some(array) = payload(&receiver) else { return Ok(None) };
    let converted = !key.is_str();
    let Some(key) = property(rt, key)? else { return Ok(None) };
    let key = match key {
        Property::Index(index) => return Ok(Some(index.is_none_or(|index| index >= array.length()))),
        Property::Named(key) => key,
    };
    if is_builtin_instance(rt, receiver, array) {
        if let Some(storage) = array.expandos()
            && dict::contains(rt, storage, key)?
        {
            dict::delitem(rt, storage, key)?;
        }
        return Ok(Some(true));
    }
    if !converted {
        return Ok(None);
    }
    // Delete the converted name here: the caller would convert the key again.
    let deleted = super::js_delete_prop(rt, Value::NONE, &[receiver, key])?;
    Ok(Some(deleted == Value::TRUE))
}

/// Appends the own keys of any typed array: the current indices, then the insertion-ordered
/// expandos of an exact instance. `true` when that is every own key; `false` for other
/// receivers and for subclass instances, whose `__dict__` keys the caller appends next.
///
/// # Errors
/// Allocation failures.
pub(super) fn append_own_keys(rt: &mut Rt, receiver: Value, out: Gc<List>) -> PyResult<bool> {
    let Some(array) = payload(&receiver) else { return Ok(false) };
    let mut index = 0;
    while index < array.length() {
        let key = integer_to_string(rt, index as i64)?;
        list::append(rt, out, key)?;
        index += 1;
    }
    if !is_builtin_instance(rt, receiver, array) {
        return Ok(false);
    }
    if let Some(storage) = array.expandos() {
        let mut cursor = 0;
        while let Some((key, _)) = dict::next_item(storage, &mut cursor) {
            list::append(rt, out, key)?;
        }
    }
    Ok(true)
}

/// `new ctor(...args)` when `ctor` is exactly a builtin typed array constructor; `None`
/// otherwise (subclasses construct through their own `__new__`/`__init__`).
///
/// # Errors
/// Errors of the base constructor.
pub(super) fn construct(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Option<Value>> {
    let Some(class) = Gc::<Type>::downcast(ctor) else { return Ok(None) };
    construct_builtin(rt, class, args)
}
