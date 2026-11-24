//! The JS property protocol of typed arrays (integer-indexed exotic objects) and the
//! allocation-free Number element access compiled code uses. The arrays themselves (storage
//! shared through `ArrayBuffer`, every element kind, subclasses, the constructors and the
//! prototype methods) live in [`super::buffers`]; this module adds no second family.
//!
//! Every typed array, subclass instances included, answers numeric keys from its elements
//! and never from the prototype chain. Exact builtin instances have no `__dict__`: their
//! ordinary named own properties are expandos in the payload, read after the live
//! `length`/`byteLength`/`byteOffset` and before `Kind.prototype`. Other named keys take the
//! ordinary property path. Exact `ArrayBuffer`/`SharedArrayBuffer` instances keep their own
//! properties as expandos the same way.
//!
//! Expando dicts are ordinary JS property storage: attributes, accessors and
//! non-extensibility live in their metadata. Elements of an immutable buffer are
//! non-writable and non-configurable; other elements are writable and configurable, so a
//! non-empty mutable typed array cannot be sealed or frozen, and one whose length can change
//! cannot be made non-extensible.

use abi::{Value, rooted};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::typeobj::Type;
use objects::{Gc, PyResult, Rt};

use super::buffers::{
    ElemKind, JsArrayBuffer, JsTypedArray, array_buffer, builtin_array_buffer, builtin_data_view, builtin_prototype,
    construct_builtin, data_view, is_builtin_instance, typed_array as payload,
};
use super::ops_helpers::{
    get_ordinary_prop, integer_to_string, js_to_string, number_of, number_text, same_value_zero,
    set_ordinary_prop,
};
use super::properties::{self, Property as OwnProperty};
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

/// An inherited named property an exact builtin instance resolves before the ordinary path
/// (its own properties answered first): the live metadata or an own entry of
/// `Kind.prototype`. `prototype` itself is no instance property even though the class
/// namespace holds it.
fn exact_named(rt: &mut Rt, receiver: Value, array: &JsTypedArray, key: Value) -> PyResult<Option<Value>> {
    let replaced = prototype_override(rt, receiver);
    if replaced.is_none() {
        if let Some(value) = metadata(array, key) {
            return Ok(Some(value));
        }
        if Gc::<Str>::exact(key).is_some_and(|text| str_is(text, "prototype")) {
            return Ok(Some(Value::UNDEFINED));
        }
    }
    rooted(rt, 2, |rt, roots| {
        roots.set(0, key);
        let parent = if let Some(proto) = replaced {
            proto
        } else {
            let Some(proto) = builtin_prototype(rt, array.kind())? else { return Ok(None) };
            roots.set(1, proto.value(rt));
            if let Some(property) = properties::own(rt, proto, key)? {
                return property.read(rt, receiver).map(Some);
            }
            // Only the original Kind.prototype link continues through Python's MRO,
            // where extracting a native descriptor returns the bound method as before.
            let parent = properties::prototype_or_default(rt, proto);
            if rt.type_of(receiver).base.get().is_none_or(|base| {
                let shared = base.js_prototype.get();
                !shared.is_obj() || parent == shared
            }) {
                return Ok(None);
            }
            parent
        };
        roots.set(1, parent);
        Ok(Some(super::ops_helpers::lookup_chain(rt, parent, receiver, key, true)?.unwrap_or(Value::UNDEFINED)))
    })
}

/// The accessors of `ArrayBuffer.prototype`/`SharedArrayBuffer.prototype` and
/// `DataView.prototype`: writes through an exact instance are ignored rather than
/// shadowing them with expandos.
fn is_buffer_accessor(text: Gc<Str>) -> bool {
    ["byteLength", "maxByteLength", "resizable", "growable", "detached", "immutable", "buffer", "byteOffset"]
        .iter()
        .any(|name| str_is(text, name))
}

/// Whether `value` is a typed array, `ArrayBuffer`/`SharedArrayBuffer` or `DataView` of any
/// class: one whose named and symbol-keyed own properties live in [`expando_storage`].
pub(super) fn is_buffer_family(value: Value) -> bool {
    payload(&value).is_some() || array_buffer(&value).is_some() || data_view(&value).is_some()
}

/// The expandos of an exact builtin typed array, buffer or `DataView`, without allocating:
/// `None` for other values (subclass instances keep a `__dict__`), `Some(None)` before the
/// first expando exists.
fn exact_expandos(rt: &Rt, receiver: Value) -> Option<Option<Gc<Dict>>> {
    if let Some(array) = payload(&receiver) {
        return is_builtin_instance(rt, receiver, array).then(|| array.expandos());
    }
    if let Some(view) = builtin_data_view(rt, &receiver) {
        return Some(view.expandos());
    }
    builtin_array_buffer(rt, &receiver).map(JsArrayBuffer::expandos)
}

/// Creates and publishes the expando dict of an exact builtin typed array, buffer or
/// `DataView`.
fn publish_expandos(rt: &mut Rt, receiver: Value) -> PyResult<Gc<Dict>> {
    rooted(rt, 2, |rt, roots| {
        roots.set(0, receiver);
        let storage = dict::new(rt)?;
        roots.set(1, storage);
        let storage = Gc::<Dict>::exact(storage).expect("fresh expando dictionary");
        if let Some(array) = payload(&receiver) {
            array.set_expandos(rt, receiver, storage);
        } else if let Some(view) = data_view(&receiver) {
            view.set_expandos(rt, receiver, storage);
        } else if let Some(buffer) = array_buffer(&receiver) {
            buffer.set_expandos(rt, receiver, storage);
        }
        Ok(storage)
    })
}

/// The one store of the named and symbol-keyed own properties of a typed array, buffer or
/// `DataView` ([`is_buffer_family`]): the expando dict of an exact builtin instance
/// (created when `create`), else the instance `__dict__` of a subclass instance. `None`
/// for other values, and for a missing store that `create` does not ask for. Reads,
/// assignments, definitions, deletions, own keys and the integrity levels all go through
/// it with the descriptor semantics of `properties`.
///
/// # Errors
/// Allocation failures.
pub(super) fn expando_storage(rt: &mut Rt, receiver: Value, create: bool) -> PyResult<Option<Gc<Dict>>> {
    match exact_expandos(rt, receiver) {
        Some(Some(storage)) => Ok(Some(storage)),
        Some(None) if create => publish_expandos(rt, receiver).map(Some),
        Some(None) => Ok(None),
        None if is_buffer_family(receiver) => {
            if create {
                objects::attrs::instance_dict(rt, receiver)
            } else {
                Ok(objects::attrs::existing_dict(rt, receiver))
            }
        }
        None => Ok(None),
    }
}

/// [`expando_storage`] without creating it, for listings that cannot allocate.
pub(super) fn existing_expandos(rt: &Rt, receiver: Value) -> Option<Gc<Dict>> {
    match exact_expandos(rt, receiver) {
        Some(storage) => storage,
        None if is_buffer_family(receiver) => objects::attrs::existing_dict(rt, receiver),
        None => None,
    }
}

/// `[[GetOwnProperty]]` of the named or symbol `key` of a typed array, buffer or `DataView`
/// from its [`expando_storage`]: outer `None` for other values.
///
/// # Errors
/// Lookup failures.
pub(super) fn own_named(rt: &mut Rt, receiver: Value, key: Value) -> PyResult<Option<Option<OwnProperty>>> {
    if !is_buffer_family(receiver) {
        return Ok(None);
    }
    match expando_storage(rt, receiver, false)? {
        Some(storage) => properties::own(rt, storage, key).map(Some),
        None => Ok(Some(None)),
    }
}

/// `receiver[key] = value` for the named or symbol `key` of a typed array, buffer or
/// `DataView`: an own property or a store refusing new keys decides by its attributes (a
/// strict refusal throws); else an exact instance stores an expando, and a subclass
/// instance takes the ordinary assignment (its class's accessors) into its `__dict__`.
fn set_named(rt: &mut Rt, receiver: Value, key: Value, value: Value) -> PyResult<()> {
    rooted(rt, 3, |rt, roots| {
        roots.set(0, receiver);
        roots.set(1, key);
        roots.set(2, value);
        let exact = exact_expandos(rt, receiver).is_some();
        if let Some(storage) = expando_storage(rt, receiver, exact)?
            && (exact || properties::own(rt, storage, key)?.is_some() || !properties::extensible(rt, storage))
        {
            return properties::set(rt, storage, key, value);
        }
        if symbols::is_symbol(rt, key) {
            return symbols::set(rt, receiver, key, value);
        }
        set_ordinary_prop(rt, receiver, key, value)
    })
}

/// `receiver[key] = value` for a symbol `key` of a typed array, buffer or `DataView`;
/// `false` for other receivers.
///
/// # Errors
/// A refused assignment's `TypeError`; allocation failures.
pub(super) fn set_symbol_property(rt: &mut Rt, receiver: Value, key: Value, value: Value) -> PyResult<bool> {
    if !is_buffer_family(receiver) {
        return Ok(false);
    }
    set_named(rt, receiver, key, value)?;
    Ok(true)
}

/// `[[DefineOwnProperty]]` of the named or symbol `key` of a typed array, buffer or
/// `DataView` in its [`expando_storage`]; `None` for other values.
///
/// # Errors
/// Allocation failures.
pub(super) fn define_named(rt: &mut Rt, receiver: Value, key: Value, requested: &properties::Descriptor) -> PyResult<Option<properties::Outcome>> {
    if !is_buffer_family(receiver) {
        return Ok(None);
    }
    rooted(rt, 2, |rt, roots| {
        roots.set(0, receiver);
        roots.set(1, key);
        let storage = expando_storage(rt, receiver, true)?.expect("a buffer family member's store");
        properties::define_checked(rt, storage, key, requested).map(Some)
    })
}

/// A native descriptor reached by a plain typed array's named method lookup. The
/// receiver class version pins the class namespace (including its `prototype` entry)
/// and the descriptor in its MRO. The instance must still lack both an own property
/// and a prototype override, and the kind prototype must lack the name and have the same parent.
pub struct MethodPlan {
    /// Version of the exact builtin receiver class.
    pub version: u32,
    /// Unbound descriptor; the call window supplies the actual receiver.
    pub descriptor: Value,
    /// Whether the expando storage exists (and needs a live check for shadowing).
    pub has_expandos: bool,
    /// Kind.prototype, a JsProtoDict.
    pub prototype: Gc<Dict>,
    /// The shared %TypedArray%.prototype.
    pub parent: Value,
}

/// Probe the ordinary unbound descriptor case without binding, invoking a getter or
/// coercing a key. Both the VM method window and its recording use this proof; property
/// extraction deliberately does not. `array` is the native payload of `receiver`.
pub fn method_plan(rt: &mut Rt, receiver: Value, array: &JsTypedArray, key: Value) -> Option<MethodPlan> {
    use objects::attrs::{MethodPlan::Method, ShadowCheck};
    use objects::descr::{NativeEntry, native_entry, receiver_fits};

    if array.flags() & super::buffers::VIEW_PROTOTYPE != 0 || !is_builtin_instance(rt, receiver, array) {
        return None;
    }
    let class = rt.type_of(receiver);
    if super::class_prototype::reparented(rt, class) {
        return None;
    }
    let Method { type_version, function, shadow: ShadowCheck::None } =
        objects::attrs::probe_method(rt, receiver, key).ok()? else { return None };
    let NativeEntry::Unbound { def, owner } = native_entry(function)? else { return None };
    let text = Gc::<Str>::exact(key)?;
    // Numeric keys, virtual properties and the hidden `prototype` name do not
    // fall through to Python attributes, even if someone installed a descriptor.
    if def.js_receiver || string_index(key).is_some() || is_fixed_name(text)
        || str_is(text, "prototype") || !receiver_fits(class, owner)
    {
        return None;
    }
    let expandos = array.expandos();
    if let Some(storage) = expandos
        && dict::find_fast(rt, storage, key)?.is_some()
    {
        return None;
    }
    let proto = dict::lookup_fast(rt, super::type_namespace(class), rt.name(objects::Name::Prototype))??;
    if !proto.is_obj() {
        return None;
    }
    let prototype = super::exact_js_dict(rt, proto)?;
    let parent = class.base.get()?.js_prototype.get();
    if !parent.is_obj() || properties::prototype(rt, prototype) != Some(parent)
        || dict::find_fast(rt, prototype, key)?.is_some()
    {
        return None;
    }
    Some(MethodPlan { version: type_version, descriptor: function, has_expandos: expandos.is_some(), prototype, parent })
}

/// `receiver[key]` for any typed array: elements for numeric keys (`undefined` out of
/// bounds, never the prototype chain), the exact-instance named properties, else the
/// ordinary named lookup. `None` for other receivers and for Symbol keys.
///
/// # Errors
/// Key conversion and lookup errors; allocation failures of BigInt elements.
pub(super) fn get_property(rt: &mut Rt, receiver: Value, key: Value) -> PyResult<Option<Value>> {
    let Some(array) = payload(&receiver) else { return buffer_get(rt, receiver, key) };
    get_typed_property(rt, receiver, array, key)
}

/// Method reads can stage an unbound descriptor without ever creating the short-lived
/// bound native. All other values get exactly the property read's receiver convention.
pub(super) fn get_method(rt: &mut Rt, receiver: Value, key: Value) -> PyResult<Option<(Value, Value)>> {
    let value = if let Some(array) = payload(&receiver) {
        if let Some(plan) = method_plan(rt, receiver, array, key) {
            return Ok(Some((plan.descriptor, receiver)));
        }
        get_typed_property(rt, receiver, array, key)?
    } else {
        buffer_get(rt, receiver, key)?
    };
    Ok(value.map(|value| method_window(receiver, value)))
}

/// An expando or replacement prototype may supply a borrowed native descriptor
/// directly (not a bound native). Give it the JS receiver, as `call_this` does;
/// its ordinary descriptor call still checks the receiver's brand.
pub(super) fn method_window(receiver: Value, value: Value) -> (Value, Value) {
    let binds = super::binds_receiver(value)
        || matches!(objects::descr::native_entry(value), Some(objects::descr::NativeEntry::Unbound { .. }));
    (value, if binds { receiver } else { Value::NO_SELF })
}

fn get_typed_property(rt: &mut Rt, receiver: Value, array: &JsTypedArray, key: Value) -> PyResult<Option<Value>> {
    let Some(key) = property(rt, key)? else { return Ok(None) };
    let key = match key {
        Property::Index(Some(index)) => return array.get(rt, index).map(Some),
        Property::Index(None) => return Ok(Some(Value::UNDEFINED)),
        Property::Named(key) => key,
    };
    if let Some(Some(property)) = own_named(rt, receiver, key)? {
        return property.read(rt, receiver).map(Some);
    }
    if is_builtin_instance(rt, receiver, array) {
        if let Some(value) = exact_named(rt, receiver, array, key)? {
            return Ok(Some(value));
        }
    } else if let Some(text) = Gc::<Str>::exact(key)
        && let Some(value) = metadata(array, key)
    {
        // JS static methods are Python descriptors on the class for interop, but they
        // cannot shadow an inherited instance accessor (notably Buffer.byteLength).
        objects::string::hash(rt, text);
        if objects::mro::lookup_cached(rt, rt.type_of(receiver), text)
            .is_some_and(|entry| rt.is_exact(entry, objects::BuiltinType::StaticMethod)
                || rt.is_exact(entry, objects::BuiltinType::ClassMethod))
            && objects::attrs::existing_dict(rt, receiver)
                .is_none_or(|storage| dict::get_str(storage, text).is_none())
        {
            return Ok(Some(value));
        }
    }
    get_ordinary_prop(rt, receiver, key).map(Some)
}

/// `receiver[name]` for an own named property of a buffer or `DataView`; `None` otherwise
/// (inherited ones come from the ordinary path).
fn buffer_get(rt: &mut Rt, receiver: Value, key: Value) -> PyResult<Option<Value>> {
    if !key.is_str() {
        return Ok(None);
    }
    match own_named(rt, receiver, key)? {
        Some(Some(property)) => property.read(rt, receiver).map(Some),
        _ => Ok(None),
    }
}

/// `receiver[key] = value` for any typed array; `false` for other receivers and for Symbol
/// keys. Even invalid numeric indices perform the element conversion before declining the
/// store, so errors and coercion side effects are preserved.
///
/// # Errors
/// Conversion and store errors; `TypeError` for an element store into a readonly buffer.
pub(super) fn set_property(rt: &mut Rt, receiver: Value, key: Value, value: Value) -> PyResult<bool> {
    let Some(array) = payload(&receiver) else { return buffer_set(rt, receiver, key, value) };
    let Some(key) = property(rt, key)? else { return Ok(false) };
    let key = match key {
        Property::Index(index) => {
            array.set_key(rt, index, value)?;
            return Ok(true);
        }
        Property::Named(key) => key,
    };
    if is_builtin_instance(rt, receiver, array)
        && Gc::<Str>::exact(key).is_some_and(is_fixed_name)
        && own_named(rt, receiver, key)?.flatten().is_none()
    {
        return Ok(true);
    }
    set_named(rt, receiver, key, value)?;
    Ok(true)
}

/// `receiver[name] = value` for a buffer or `DataView`; `false` for other receivers.
fn buffer_set(rt: &mut Rt, receiver: Value, key: Value, value: Value) -> PyResult<bool> {
    if !key.is_str() || !is_buffer_family(receiver) {
        return Ok(false);
    }
    if exact_expandos(rt, receiver).is_some()
        && Gc::<Str>::exact(key).is_some_and(is_buffer_accessor)
        && own_named(rt, receiver, key)?.flatten().is_none()
    {
        return Ok(true);
    }
    set_named(rt, receiver, key, value)?;
    Ok(true)
}

/// `[[Set]](key, value, receiver)` of the typed array `target` for `Reflect.set`: `Some(true)`
/// or `Some(false)` when the integer-indexed rules decide (an element of an immutable buffer
/// is refused without converting `value`; an invalid index through another receiver
/// succeeds trivially), `None` when the caller continues with the ordinary set (named keys,
/// Symbols, a valid mutable element seen through another receiver).
///
/// # Errors
/// Key and element conversion errors.
pub(super) fn set_property_checked(rt: &mut Rt, target: Value, key: Value, value: Value, receiver: Value) -> PyResult<Option<bool>> {
    let Some(array) = payload(&target) else { return Ok(None) };
    let Some(Property::Index(index)) = property(rt, key)? else { return Ok(None) };
    if target == receiver {
        if array.is_readonly() {
            return Ok(Some(false));
        }
        array.set_key(rt, index, value)?;
        return Ok(Some(true));
    }
    if index.is_none_or(|index| index >= array.length()) {
        return Ok(Some(true));
    }
    if array.is_readonly() {
        return Ok(Some(false));
    }
    Ok(None)
}

/// `[[GetOwnProperty]]` of a typed array, buffer or `DataView`: its elements, and its
/// named and symbol-keyed properties from [`expando_storage`]. `None` for other values.
///
/// # Errors
/// Key conversion errors; allocation failures of BigInt elements; getter-free lookups only.
pub(super) fn own_property(rt: &mut Rt, object: Value, key: Value) -> PyResult<Option<Option<OwnProperty>>> {
    let name = if let Some(array) = payload(&object) {
        match property(rt, key)? {
            Some(Property::Index(Some(index))) if index < array.length() => {
                let value = array.get(rt, index)?;
                let mutable = !array.is_readonly();
                return Ok(Some(Some(OwnProperty::data(value, mutable, true, mutable))));
            }
            Some(Property::Index(_)) => return Ok(Some(None)),
            Some(Property::Named(name)) => name,
            None => key,
        }
    } else {
        key
    };
    own_named(rt, object, name)
}

/// The fields of a property descriptor for [`define_own_property`]; absent fields are `None`.
#[derive(Clone, Copy, Default)]
pub(super) struct DefineRequest {
    pub value: Option<Value>,
    pub getter: Option<Value>,
    pub setter: Option<Value>,
    pub writable: Option<bool>,
    pub enumerable: Option<bool>,
    pub configurable: Option<bool>,
}

/// `SameValue` of an element and a descriptor value (no conversion).
fn same_value(a: Value, b: Value) -> bool {
    if let (Some(x), Some(y)) = (number_of(a), number_of(b))
        && x == 0.0
        && y == 0.0
    {
        return x.is_sign_negative() == y.is_sign_negative();
    }
    same_value_zero(a, b)
}

/// `[[DefineOwnProperty]]` of a typed array for a numeric key: `Some(accepted)`; `None` for
/// other values, Symbols and named keys (defined in [`expando_storage`] or `__dict__`).
/// Mutable elements are writable, enumerable, configurable data properties whose value may
/// change; immutable ones accept only a descriptor compatible with their current state.
///
/// # Errors
/// Key and element conversion errors.
pub(super) fn define_own_property(rt: &mut Rt, object: Value, key: Value, request: DefineRequest) -> PyResult<Option<bool>> {
    let Some(array) = payload(&object) else { return Ok(None) };
    let Some(Property::Index(index)) = property(rt, key)? else { return Ok(None) };
    let Some(index) = index.filter(|&index| index < array.length()) else { return Ok(Some(false)) };
    let accessor = request.getter.is_some() || request.setter.is_some();
    if request.enumerable == Some(false) || accessor {
        return Ok(Some(false));
    }
    if array.is_readonly() {
        if request.configurable == Some(true) || request.writable == Some(true) {
            return Ok(Some(false));
        }
        if let Some(value) = request.value {
            let current = array.get(rt, index)?;
            return Ok(Some(same_value(current, value)));
        }
        return Ok(Some(true));
    }
    if request.configurable == Some(false) || request.writable == Some(false) {
        return Ok(Some(false));
    }
    if let Some(value) = request.value {
        array.set(rt, index, value)?;
    }
    Ok(Some(true))
}

/// `[[PreventExtensions]]` of a typed array or buffer: `Some(false)` for a mutable typed
/// array whose length can change, else records non-extensibility in its property storage.
/// `None` for other values.
///
/// # Errors
/// Allocation failures.
pub(super) fn prevent_extensions(rt: &mut Rt, object: Value) -> PyResult<Option<bool>> {
    if let Some(array) = payload(&object) {
        if !array.is_fixed_length() && !array.is_readonly() {
            return Ok(Some(false));
        }
    } else if !is_buffer_family(object) {
        return Ok(None);
    }
    let storage = rooted(rt, 1, |rt, roots| {
        roots.set(0, object);
        expando_storage(rt, object, true)
    })?;
    if let Some(storage) = storage {
        properties::prevent_extensions(rt, storage)?;
    }
    Ok(Some(true))
}

/// `Object.seal` (`freeze` false) / `Object.freeze` of a typed array or buffer:
/// `Some(false)` when refused (the caller raises `TypeError`): the array cannot be made
/// non-extensible, or it has mutable elements, which stay writable and configurable.
/// `None` for other values.
///
/// # Errors
/// Allocation failures.
pub(super) fn integrity(rt: &mut Rt, object: Value, freeze: bool) -> PyResult<Option<bool>> {
    match prevent_extensions(rt, object)? {
        Some(true) => {}
        other => return Ok(other),
    }
    if let Some(array) = payload(&object)
        && array.length() > 0
        && !array.is_readonly()
    {
        return Ok(Some(false));
    }
    if let Some(storage) = expando_storage(rt, object, false)? {
        properties::seal(rt, storage, freeze)?;
    }
    Ok(Some(true))
}

/// `Object.isSealed` (`frozen` false) / `Object.isFrozen` of a typed array or buffer; `None`
/// for other values.
///
/// # Errors
/// Lookup failures.
pub(super) fn test_integrity(rt: &mut Rt, object: Value, frozen: bool) -> PyResult<Option<bool>> {
    if !is_buffer_family(object) {
        return Ok(None);
    }
    let Some(storage) = expando_storage(rt, object, false)? else { return Ok(Some(false)) };
    if let Some(array) = payload(&object)
        && array.length() > 0
        && !array.is_readonly()
    {
        return Ok(Some(false));
    }
    properties::sealed(rt, storage, frozen).map(Some)
}

/// The `[[Prototype]]` an exact builtin typed array got from `Object.setPrototypeOf`
/// (kept in its expandos' metadata); `None` while it is `Kind.prototype`.
pub(super) fn prototype_override(rt: &Rt, object: Value) -> Option<Value> {
    payload(&object)?;
    properties::prototype(rt, exact_expandos(rt, object)??)
}

/// `[[SetPrototypeOf]]` of an exact builtin typed array; `None` for other values.
pub(super) fn set_prototype(rt: &mut Rt, object: Value, proto: Value) -> PyResult<Option<properties::Outcome>> {
    if payload(&object).is_none() || exact_expandos(rt, object).is_none() {
        return Ok(None);
    }
    if properties::object_prototype(rt, object)? == proto {
        return Ok(Some(Ok(())));
    }
    if is_extensible(rt, object) == Some(false) {
        return Ok(Some(Err("Attempted to assign to readonly property.")));
    }
    rooted(rt, 2, |rt, roots| {
        roots.set(0, object);
        roots.set(1, proto);
        let mut next = proto;
        for _ in 0..super::ops_helpers::MAX_CHAIN {
            if next == object {
                return Ok(Some(Err("Cyclic __proto__ value")));
            }
            if next.is_none() || !super::is_js_object(next) {
                break;
            }
            next = properties::object_prototype(rt, next)?;
        }
        let storage = expando_storage(rt, object, true)?.expect("an exact typed array's expandos");
        properties::override_prototype(rt, storage, proto)?;
        payload(&object).expect("a typed array").mark_prototype_replaced();
        Ok(Some(Ok(())))
    })
}

/// `Object.isExtensible` of a typed array, buffer or `DataView`; `None` for other values.
pub(super) fn is_extensible(rt: &Rt, object: Value) -> Option<bool> {
    if !is_buffer_family(object) {
        return None;
    }
    Some(existing_expandos(rt, object).is_none_or(|storage| properties::extensible(rt, storage)))
}

/// `key in receiver` (`own` false) or `HasOwnProperty` for any typed array. `None` for other
/// receivers, Symbol keys, and string names left to the ordinary path.
///
/// # Errors
/// Key conversion and lookup errors.
pub(super) fn has_property(rt: &mut Rt, receiver: Value, key: Value, own: bool) -> PyResult<Option<bool>> {
    let Some(array) = payload(&receiver) else {
        // A buffer's or `DataView`'s own properties; everything else is on its prototype.
        if key.is_str() && own_named(rt, receiver, key)?.flatten().is_some() {
            return Ok(Some(true));
        }
        return Ok(None);
    };
    let converted = !key.is_str();
    let Some(key) = property(rt, key)? else { return Ok(None) };
    let key = match key {
        Property::Index(index) => return Ok(Some(index.is_some_and(|index| index < array.length()))),
        Property::Named(key) => key,
    };
    if own_named(rt, receiver, key)?.flatten().is_some() {
        return Ok(Some(true));
    }
    if is_builtin_instance(rt, receiver, array) {
        if own {
            return Ok(Some(false));
        }
        if let Some(proto) = prototype_override(rt, receiver) {
            return rooted(rt, 1, |rt, roots| {
                roots.set(0, key);
                Ok(Some(super::ops_helpers::lookup_chain(rt, proto, receiver, key, false)?.is_some()))
            });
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

/// `delete receiver[key]` for any typed array, buffer or `DataView`: elements are not
/// configurable, invalid and out-of-bounds indices delete trivially, and named and symbol
/// keys leave [`expando_storage`] (a non-configurable one is the strict `TypeError`). `None`
/// for other receivers.
///
/// # Errors
/// Key conversion and deletion errors.
pub(super) fn delete_property(rt: &mut Rt, receiver: Value, key: Value) -> PyResult<Option<bool>> {
    if !is_buffer_family(receiver) {
        return Ok(None);
    }
    let key = match payload(&receiver) {
        Some(array) => match property(rt, key)? {
            Some(Property::Index(index)) => return Ok(Some(index.is_none_or(|index| index >= array.length()))),
            Some(Property::Named(key)) => key,
            None => key,
        },
        None => properties::key(rt, key)?,
    };
    rooted(rt, 1, |rt, roots| {
        roots.set(0, key);
        if let Some(storage) = expando_storage(rt, receiver, false)? {
            properties::delete(rt, storage, key)?;
        }
        Ok(Some(true))
    })
}

/// Appends the own string keys of any typed array, buffer or `DataView`: the current
/// indices, then the insertion-ordered string keys of [`expando_storage`] (only the
/// enumerable ones when `enumerable_only`). `true` when that is every such key; `false` for
/// other receivers.
///
/// # Errors
/// Allocation and lookup failures.
pub(super) fn append_own_keys(rt: &mut Rt, receiver: Value, out: Gc<List>, enumerable_only: bool) -> PyResult<bool> {
    if !is_buffer_family(receiver) {
        return Ok(false);
    }
    if let Some(array) = payload(&receiver) {
        let mut index = 0;
        while index < array.length() {
            let key = integer_to_string(rt, index as i64)?;
            list::append(rt, out, key)?;
            index += 1;
        }
    }
    if let Some(storage) = existing_expandos(rt, receiver) {
        let mut cursor = 0;
        while let Some((key, _)) = dict::next_item(storage, &mut cursor) {
            if key.is_str()
                && (!enumerable_only || properties::own(rt, storage, key)?.is_some_and(OwnProperty::enumerable))
            {
                list::append(rt, out, key)?;
            }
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
