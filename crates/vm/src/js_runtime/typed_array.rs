//! The JS property protocol of typed arrays (integer-indexed exotic objects) and the
//! allocation-free Number element access compiled code uses. The arrays themselves (storage
//! shared through `ArrayBuffer`, every element kind, subclasses, the constructors and the
//! prototype methods) live in [`super::buffers`]; this module adds no second family.
//!
//! Every typed array, subclass instances included, answers numeric keys from its elements
//! and never from the prototype chain. Exact builtin instances have no `__dict__`: their
//! ordinary own properties are expandos in the payload, read before any inherited method
//! or accessor (including the live `length`/`byteLength`/`byteOffset`). Exact `ArrayBuffer`,
//! `SharedArrayBuffer` and `DataView` instances keep their own properties the same way.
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
use objects::native::Native;
use objects::{Gc, PyResult, Rt};

use super::buffers::{
    ElemKind, JsArrayBuffer, JsDataView, JsTypedArray, array_buffer, builtin_prototype,
    construct_builtin, data_view, is_builtin_instance, is_typed_array_payload, typed_array as payload,
};
use super::ops_helpers::{
    get_ordinary_prop, integer_to_string, number_of, number_text, same_value_zero,
};
use super::properties::{self, Property as OwnProperty};
use super::{str_is, symbols};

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

    /// Whether JS writes raise; [`indexed_set`] refuses them.
    #[inline]
    pub fn is_readonly(self) -> bool {
        self.0.is_readonly()
    }

    /// Loads a JS Number, or `undefined` past the end.
    #[inline]
    pub fn load(self, index: usize) -> Value {
        self.0.number_at(index)
    }
}

/// Guards a Number typed array's native storage, including subclasses. Numeric keys are
/// integer-indexed exotic even with a replaced prototype; ordinary named properties are not.
#[inline]
pub fn storage_view(value: &Value) -> Option<TypedArray<'_>> {
    payload(value).filter(|array| !array.kind().is_bigint()).map(TypedArray)
}

/// Integer-indexed exotic read for the VM's computed-key cache and compiled helpers.
/// A numeric miss is `undefined`; another brand or a non-Number key needs ordinary dispatch.
#[inline]
pub fn indexed_get(object: &Value, key: Value) -> Option<Value> {
    let index = numeric_index(key)?;
    let view = storage_view(object)?;
    Some(index.map_or(Value::UNDEFINED, |index| view.load(index)))
}

/// [`indexed_get`] on a receiver whose native operations table is `operations` and whose
/// element kind is `kind`, as a site trained them, with an int key: one pointer and one byte
/// compared, no type or kind dispatch. `None` for any other receiver or key.
#[inline(always)]
pub fn hinted_get(object: Value, key: Value, operations: usize, kind: ElemKind) -> Option<Value> {
    let native = Gc::<Native>::downcast(object)?;
    if native.operations_address() != operations || !key.is_int() {
        return None;
    }
    let index = usize::try_from(key.as_int()).ok()?;
    // SAFETY: the trained operations table belongs to the typed array payload type.
    unsafe { objects::native::get_unchecked::<JsTypedArray>(&object) }.number_of_kind(kind, index)
}

/// [`indexed_set`] as [`hinted_get`] reads: `false`, with nothing stored, for any other
/// receiver, key or value.
#[inline(always)]
pub fn hinted_set(object: Value, key: Value, value: Value, operations: usize, kind: ElemKind) -> bool {
    let Some(native) = Gc::<Native>::downcast(object) else { return false };
    if native.operations_address() != operations || !key.is_int() {
        return false;
    }
    let Ok(index) = usize::try_from(key.as_int()) else { return false };
    // SAFETY: the trained operations table belongs to the typed array payload type.
    unsafe { objects::native::get_unchecked::<JsTypedArray>(&object) }.store_of_kind(kind, index, value)
}

/// Callback-free computed-key store. A miss leaves coercion and any write to the original
/// instruction, including when a value must be converted at an invalid numeric index.
#[inline]
#[must_use]
pub fn indexed_set(object: &Value, key: Value, value: Value) -> bool {
    let Some(index) = numeric_index(key) else { return false };
    storage_view(object).is_some_and(|view| view.0.store_primitive(index, value))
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

/// Whether a property-key lookup that misses on `object` must stop instead of searching
/// the prototype. Callers have already performed `ToPropertyKey`.
pub(super) fn element_key(object: Value, key: Value) -> bool {
    payload(&object).is_some() && (numeric_index(key).is_some() || string_index(key).is_some())
}

enum Property {
    /// A canonical numeric key; `None` when it is no valid integer index.
    Index(Option<usize>),
    /// An ordinary string or symbol key.
    Named(Value),
}

/// `ToPropertyKey` and the numeric classification, converting at most once.
fn property(rt: &mut Rt, key: Value) -> PyResult<Property> {
    if let Some(index) = numeric_index(key) {
        return Ok(Property::Index(index));
    }
    let key = properties::key(rt, key)?;
    Ok(match string_index(key) {
        Some(index) => Property::Index(index),
        None => Property::Named(key),
    })
}

/// Builtin metadata names that cannot use the native method shortcut.
fn is_fixed_name(text: Gc<Str>) -> bool {
    ["length", "byteLength", "byteOffset", "buffer", "BYTES_PER_ELEMENT"].iter().any(|name| str_is(text, name))
}

/// Check `Kind.prototype` before consulting descriptors on the shared base via Python's
/// MRO. Only do the latter while the original prototype link is still in place.
fn exact_named(rt: &mut Rt, receiver: Value, array: &JsTypedArray, key: Value) -> PyResult<Option<Value>> {
    rooted(rt, 2, |rt, roots| {
        roots.set(0, key);
        let Some(proto) = builtin_prototype(rt, array.kind())? else { return Ok(None) };
        roots.set(1, proto.value(rt));
        if let Some(property) = properties::own(rt, proto, key)? {
            return property.read(rt, receiver).map(Some);
        }
        let parent = properties::prototype_or_default(rt, proto);
        if rt.type_of(receiver).base.get().is_some_and(|base| parent == base.js_prototype.get()) {
            // `prototype` on the constructor is not an instance property.
            if Gc::<Str>::exact(key).is_none_or(|text| !str_is(text, "prototype")) {
                return Ok(None);
            }
        }
        Ok(Some(super::ops_helpers::lookup_chain(rt, parent, receiver, key, true)?.unwrap_or(Value::UNDEFINED)))
    })
}


/// Whether `value` is a typed array, `ArrayBuffer`/`SharedArrayBuffer` or `DataView` of any
/// class. Named and symbol-keyed own properties on these objects take the JS descriptor
/// protocol even when their payload also supports native or Python attribute lookups.
#[inline]
pub fn is_buffer_family(value: Value) -> bool {
    use core::any::TypeId;
    let Some(id) = Gc::<objects::native::Native>::downcast(value).and_then(|obj| obj.payload_type()) else {
        return false;
    };
    is_typed_array_payload(id) || id == TypeId::of::<JsArrayBuffer>() || id == TypeId::of::<JsDataView>()
}

/// Outer `None` means not a buffer/view; inner `None` means no payload dictionary.
fn payload_expandos(receiver: Value) -> Option<Option<Gc<Dict>>> {
    if let Some(array) = payload(&receiver) {
        return Some(array.expandos());
    }
    if let Some(view) = data_view(&receiver) {
        return Some(view.expandos());
    }
    array_buffer(&receiver).map(|buffer| buffer.expandos())
}

/// Publishes a dictionary in the payload of a buffer or view without an instance dict.
fn publish_expandos(rt: &mut Rt, receiver: Value) -> PyResult<Gc<Dict>> {
    rooted(rt, 2, |rt, roots| {
        roots.set(0, receiver);
        let storage = dict::new(rt)?;
        roots.set(1, storage);
        // An allocation observer can attach and populate the sidecar during
        // allocation of this table; do not erase the observer's properties.
        if let Some(Some(existing)) = payload_expandos(receiver) { return Ok(existing); }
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
/// `DataView` ([`is_buffer_family`]): use the subclass's instance dict when available,
/// otherwise its lazy payload dictionary (created when `create`). `None`
/// for other values, and for a missing store that `create` does not ask for. Reads,
/// assignments, definitions, deletions, own keys and the integrity levels all go through
/// it with the descriptor semantics of `properties`.
///
/// # Errors
/// Allocation failures.
pub(super) fn expando_storage(rt: &mut Rt, receiver: Value, create: bool) -> PyResult<Option<Gc<Dict>>> {
    let Some(storage) = payload_expandos(receiver) else { return Ok(None) };
    if rt.type_of(receiver).layout().has_dict() {
        return if create {
            objects::attrs::instance_dict(rt, receiver)
        } else {
            Ok(objects::attrs::existing_dict(rt, receiver))
        };
    }
    if create && storage.is_none() {
        return publish_expandos(rt, receiver).map(Some);
    }
    Ok(storage)
}

/// [`expando_storage`] without creating it, for listings that cannot allocate.
pub fn existing_expandos(rt: &Rt, receiver: Value) -> Option<Gc<Dict>> {
    let storage = payload_expandos(receiver)?;
    if rt.type_of(receiver).layout().has_dict() {
        objects::attrs::existing_dict(rt, receiver)
    } else {
        storage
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

/// Ordinary `[[Set]]`: resolve the descriptor along the real prototype chain. Its setter
/// receives the JS object, never the dictionary backing the object's own properties.
fn set_named(rt: &mut Rt, receiver: Value, key: Value, value: Value) -> PyResult<()> {
    if super::proxy::set(rt, receiver, key, value, receiver)? {
        Ok(())
    } else {
        Err(super::type_error(rt, "Attempted to assign to readonly property."))
    }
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

/// The concrete kind's prototype does not shadow `key`, and still inherits from the
/// shared base. A trace guards its keys and parent in addition to the class version.
fn unshadowed_kind_prototype(rt: &Rt, class: Gc<Type>, key: Value) -> Option<(Gc<Dict>, Value)> {
    let proto = dict::lookup_fast(rt, super::type_namespace(class), rt.name(objects::Name::Prototype))??;
    let prototype = super::exact_js_dict(rt, proto)?;
    let parent = class.base.get()?.js_prototype.get();
    if !parent.is_obj() || properties::prototype(rt, prototype) != Some(parent)
        || dict::find_fast(rt, prototype, key)?.is_some()
    {
        return None;
    }
    Some((prototype, parent))
}

/// Proof for reading a live native `length`, `byteLength` or `byteOffset` directly.
/// Guard the class version, absence of expando storage, Kind.prototype's keys version
/// and its parent link. The type version covers replacement of the shared base getter.
pub fn metadata_plan(rt: &Rt, receiver: Value, key: Value) -> Option<(u32, Gc<Dict>, Value)> {
    let array = payload(&receiver)?;
    if array.flags() & super::buffers::VIEW_PROTOTYPE != 0
        || !is_builtin_instance(rt, receiver, array) || array.expandos().is_some()
    {
        return None;
    }
    let text = Gc::<Str>::exact(key)?;
    let class = rt.type_of(receiver);
    if super::class_prototype::reparented(rt, class) {
        return None;
    }
    string::hash(rt, text);
    let getter = objects::mro::lookup_cached(rt, class, text)?;
    let base = class.base.get()?;
    let def = objects::descr::native_def(getter)?;
    if objects::descr::getset_owner(getter) != Some(base)
        || !matches!(def.name, "length" | "byteLength" | "byteOffset") || !str_is(text, def.name)
    {
        return None;
    }
    let (prototype, parent) = unshadowed_kind_prototype(rt, class, key)?;
    let version = class.version.get();
    (version != 0).then_some((version, prototype, parent))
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
    let (prototype, parent) = unshadowed_kind_prototype(rt, class, key)?;
    Some(MethodPlan { version: type_version, descriptor: function, has_expandos: expandos.is_some(), prototype, parent })
}

/// Whether the own property storage of the buffer, view or typed array `receiver` (its
/// payload expandos, or a subclass instance's `__dict__`) is absent, or is a plain table
/// without descriptor metadata (which also holds a replaced `[[Prototype]]`) that lacks
/// `key`. Calls nothing and allocates nothing: a cache hit's check.
#[inline]
pub fn lacks_own(rt: &Rt, receiver: Value, key: Value) -> bool {
    let Some(storage) = existing_expandos(rt, receiver) else { return true };
    Gc::<Dict>::exact(storage.value(rt)).is_some()
        && dict::metadata(storage).is_none()
        && matches!(dict::find_fast(rt, storage, key), Some(None))
}

/// What a named read or method load of a typed array finds past its own properties
/// ([`member_plan`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Member {
    /// A method to call with the receiver as `this`: a JS method of a subclass prototype,
    /// or a native method of the kind or of `%TypedArray%.prototype`.
    Method(Value),
    /// The shared native getter of `length`, `byteLength` or `byteOffset`, which reads the
    /// view's live metadata.
    Metadata,
}

/// A named read or method load of a typed array (an exact builtin instance or a subclass
/// instance, `Buffer` among them) that an inline cache can pin. A hit needs:
/// - the receiver class at `version`, which pins its MRO, every namespace and prototype
///   view on it, and that no prototype on the way was reparented;
/// - no own property `key` and no replaced `[[Prototype]]` ([`lacks_own`]), and the view's
///   [`super::buffers::VIEW_PROTOTYPE`] flag clear;
/// - when `kind_prototype` is set (the member lies past a subclass's own prototypes), the
///   kind's prototype dict at the keys version it has now (it lacks `key`) and still
///   inheriting from the given `%TypedArray%.prototype`.
#[derive(Clone, Copy, Debug)]
pub struct MemberPlan {
    /// The receiver class's version.
    pub version: u32,
    /// The kind prototype and its parent, when the lookup passes it.
    pub kind_prototype: Option<(Gc<Dict>, Value)>,
    /// The member found.
    pub member: Member,
}

/// Probes `receiver.key` (`method`: a method load) on a typed array without running a
/// getter, coercing or allocating. A JS method found on a subclass prototype precedes the
/// kind prototype; past it only a native method of the kind or `%TypedArray%.prototype`
/// (as [`method_plan`] admits for exact instances) or the live metadata getters qualify.
pub fn member_plan(rt: &mut Rt, receiver: Value, key: Value, method: bool) -> Option<MemberPlan> {
    use objects::descr::{NativeEntry, native_entry, receiver_fits};

    let array = payload(&receiver)?;
    let text = Gc::<Str>::exact(key)?;
    if array.flags() & super::buffers::VIEW_PROTOTYPE != 0
        || string_index(key).is_some()
        || str_is(text, "prototype")
        || str_is(text, "constructor")
        || string::narrow_units(&text).is_some_and(|units| units.starts_with(b"__"))
        || !lacks_own(rt, receiver, key)
    {
        return None;
    }
    let class = rt.type_of(receiver);
    let version = class.version.get();
    if version == 0 || super::class_prototype::reparented(rt, class) {
        return None;
    }
    string::hash(rt, text);
    let kind_class = super::type_rt(rt, &super::buffers::JS_TYPED_ARRAY_KINDS[array.kind() as usize])?;
    let mut owner = None;
    for base in objects::mro::mro_types(class) {
        if base == kind_class {
            break;
        }
        // A JS class's namespace also holds its statics (`Buffer.byteLength`): only the keys
        // of its prototype view are members of its instances.
        let owns = if super::class_prototype::is_js_class(base) {
            super::class_prototype::proto_has(rt, base, key)?
        } else {
            dict::find_fast(rt, super::type_namespace(base), key)?.is_some()
        };
        if owns {
            owner = Some(base);
            break;
        }
    }
    if let Some(owner) = owner {
        // A subclass prototype member: JS finds it before the kind prototype. A JS function,
        // or a native prototype method taking `this` (`Buffer`'s natives), whose value the
        // class version pins.
        let function = dict::lookup_fast(rt, super::type_namespace(owner), key)??;
        let callable = Gc::<crate::function::Function>::exact(function).is_some()
            || matches!(native_entry(function), Some(NativeEntry::Bound { def, .. }) if def.js_receiver);
        return (method && super::class_prototype::is_js_class(owner) && callable)
            .then_some(MemberPlan { version, kind_prototype: None, member: Member::Method(function) });
    }
    // Past the subclasses (whose statics may share the key) the kind's lookup decides.
    let found = objects::mro::lookup_cached(rt, kind_class, text)?;
    let kind_prototype = unshadowed_kind_prototype(rt, kind_class, key)?;
    let member = if method {
        let NativeEntry::Unbound { def, owner } = native_entry(found)? else { return None };
        if def.js_receiver || is_fixed_name(text) || !receiver_fits(class, owner) {
            return None;
        }
        Member::Method(found)
    } else {
        let def = objects::descr::native_def(found)?;
        if objects::descr::getset_owner(found) != kind_class.base.get()
            || !matches!(def.name, "length" | "byteLength" | "byteOffset")
            || !str_is(text, def.name)
        {
            return None;
        }
        Member::Metadata
    };
    Some(MemberPlan { version, kind_prototype: Some(kind_prototype), member })
}

/// `receiver[key]` for a buffer or view. Typed arrays decide every canonical numeric key
/// here, including misses. `None` leaves another receiver or an inherited ordinary buffer
/// property to the caller.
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
    let key = match property(rt, key)? {
        Property::Index(Some(index)) => return array.get(rt, index).map(Some),
        Property::Index(None) => return Ok(Some(Value::UNDEFINED)),
        Property::Named(name) if name != key => {
            return rooted(rt, 1, |rt, roots| {
                roots.set(0, name);
                super::ops_helpers::get_prop(rt, receiver, name).map(Some)
            });
        }
        Property::Named(key) => key,
    };
    if let Some(Some(property)) = own_named(rt, receiver, key)? {
        return property.read(rt, receiver).map(Some);
    }
    if symbols::is_symbol(rt, key) {
        return super::ops_helpers::get_prop(rt, receiver, key).map(Some);
    }
    if let Some(proto) = prototype_override(rt, receiver) {
        return Ok(Some(super::ops_helpers::lookup_chain(rt, proto, receiver, key, true)?.unwrap_or(Value::UNDEFINED)));
    }
    if is_builtin_instance(rt, receiver, array) {
        if let Some(value) = exact_named(rt, receiver, array, key)? {
            return Ok(Some(value));
        }
    } else if Gc::<Str>::exact(key).is_some_and(is_fixed_name) {
        // JS statics are not instance properties (notably Buffer.byteLength).
        let proto = properties::object_prototype(rt, receiver)?;
        return Ok(Some(super::ops_helpers::lookup_chain(rt, proto, receiver, key, true)?.unwrap_or(Value::UNDEFINED)));
    }
    get_ordinary_prop(rt, receiver, key).map(Some)
}

/// An `ArrayBuffer`, `SharedArrayBuffer`, or `DataView` has no indexed exotic keys.
fn buffer_get(rt: &mut Rt, receiver: Value, key: Value) -> PyResult<Option<Value>> {
    if !is_buffer_family(receiver) {
        return Ok(None);
    }
    let name = properties::key(rt, key)?;
    if name != key {
        return rooted(rt, 1, |rt, roots| {
            roots.set(0, name);
            super::ops_helpers::get_prop(rt, receiver, name).map(Some)
        });
    }
    if let Some(Some(property)) = own_named(rt, receiver, name)? {
        return property.read(rt, receiver).map(Some);
    }
    if let Some(proto) = prototype_override(rt, receiver) {
        return Ok(Some(super::ops_helpers::lookup_chain(rt, proto, receiver, name, true)?.unwrap_or(Value::UNDEFINED)));
    }
    Ok(None)
}

/// `receiver[key] = value` for a buffer or view; `false` for other receivers. Even invalid
/// typed-array indices perform element conversion before declining the store, preserving
/// errors and coercion side effects.
///
/// # Errors
/// Conversion and store errors; `TypeError` for an element store into a readonly buffer.
pub(super) fn set_property(rt: &mut Rt, receiver: Value, key: Value, value: Value) -> PyResult<bool> {
    let Some(array) = payload(&receiver) else {
        if !is_buffer_family(receiver) {
            return Ok(false);
        }
        let name = properties::key(rt, key)?;
        set_named(rt, receiver, name, value)?;
        return Ok(true);
    };
    let key = match property(rt, key)? {
        Property::Index(index) => {
            array.set_key(rt, index, value)?;
            return Ok(true);
        }
        Property::Named(key) => key,
    };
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
    let Property::Index(index) = property(rt, key)? else { return Ok(None) };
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
            Property::Index(Some(index)) if index < array.length() => {
                let value = array.get(rt, index)?;
                let mutable = !array.is_readonly();
                return Ok(Some(Some(OwnProperty::data(value, mutable, true, mutable))));
            }
            Property::Index(_) => return Ok(Some(None)),
            Property::Named(name) => name,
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
    let Property::Index(index) = property(rt, key)? else { return Ok(None) };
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

/// An instance-specific `[[Prototype]]`, kept in the same storage as its own properties.
pub(super) fn prototype_override(rt: &Rt, object: Value) -> Option<Value> {
    properties::prototype(rt, existing_expandos(rt, object)?)
}

/// `[[SetPrototypeOf]]` of a buffer or view, including native-payload subclasses.
pub(super) fn set_prototype(rt: &mut Rt, object: Value, proto: Value) -> PyResult<Option<properties::Outcome>> {
    if !is_buffer_family(object) {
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
        let storage = expando_storage(rt, object, true)?.expect("a buffer family member's store");
        properties::override_prototype(rt, storage, proto)?;
        if let Some(array) = payload(&object) {
            array.mark_prototype_replaced();
        }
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

/// `key in receiver` (`own` false) or `HasOwnProperty` for any buffer or view. Index
/// misses on typed arrays do not search the prototype chain.
///
/// # Errors
/// Key conversion and lookup errors.
pub(super) fn has_property(rt: &mut Rt, receiver: Value, key: Value, own: bool) -> PyResult<Option<bool>> {
    let name = if let Some(array) = payload(&receiver) {
        match property(rt, key)? {
            Property::Index(index) => return Ok(Some(index.is_some_and(|index| index < array.length()))),
            Property::Named(name) => name,
        }
    } else if is_buffer_family(receiver) {
        properties::key(rt, key)?
    } else {
        return Ok(None);
    };
    rooted(rt, 2, |rt, roots| {
        roots.set(0, name);
        if own_named(rt, receiver, name)?.flatten().is_some() {
            return Ok(Some(true));
        }
        if own {
            return Ok(Some(false));
        }
        let proto = properties::object_prototype(rt, receiver)?;
        roots.set(1, proto);
        Ok(Some(super::ops_helpers::lookup_chain(rt, proto, receiver, name, false)?.is_some()))
    })
}

/// `delete receiver[key]` for any typed array, buffer or `DataView`: elements are not
/// configurable, invalid and out-of-bounds indices delete trivially, and named and symbol
/// keys leave [`expando_storage`] (a non-configurable one is the strict `TypeError`). `None`
/// for other receivers.
///
/// # Errors
/// Key conversion and deletion errors.
pub(super) fn delete_property(rt: &mut Rt, receiver: Value, key: Value) -> PyResult<Option<bool>> {
    remove_property(rt, receiver, key, true)
}

/// `Reflect.deleteProperty` reports a non-configurable named property as `false` instead
/// of raising the assignment/deletion error. Both forms keep the integer-indexed rules.
pub(super) fn delete_property_checked(rt: &mut Rt, receiver: Value, key: Value) -> PyResult<Option<bool>> {
    remove_property(rt, receiver, key, false)
}

fn remove_property(rt: &mut Rt, receiver: Value, key: Value, strict: bool) -> PyResult<Option<bool>> {
    let name = if let Some(array) = payload(&receiver) {
        match property(rt, key)? {
            Property::Index(index) => return Ok(Some(index.is_none_or(|index| index >= array.length()))),
            Property::Named(name) => name,
        }
    } else if is_buffer_family(receiver) {
        properties::key(rt, key)?
    } else {
        return Ok(None);
    };
    rooted(rt, 1, |rt, roots| {
        roots.set(0, name);
        if let Some(storage) = existing_expandos(rt, receiver) {
            let outcome = properties::remove(rt, storage, name)?;
            if !strict {
                return Ok(Some(outcome.is_ok()));
            }
            properties::strict(rt, outcome)?;
        }
        Ok(Some(true))
    })
}

/// Appends the own string keys of any typed array, buffer or `DataView`: the current
/// typed-array indices, then its named expandos. On ordinary buffers and `DataView`s,
/// expando array-index names precede other strings. `enumerable_only` filters both.
/// Returns `false` for other receivers.
///
/// # Errors
/// Allocation and lookup failures.
pub(super) fn append_own_keys(rt: &mut Rt, receiver: Value, out: Gc<List>, enumerable_only: bool) -> PyResult<bool> {
    if !is_buffer_family(receiver) {
        return Ok(false);
    }
    let array = payload(&receiver);
    if let Some(array) = array {
        for index in 0..array.length() {
            let key = integer_to_string(rt, index as i64)?;
            list::append(rt, out, key)?;
        }
    }
    if let Some(storage) = existing_expandos(rt, receiver) {
        let filter = enumerable_only && dict::metadata(storage).is_some();
        let append = |rt: &mut Rt, original: Value, key: Value| {
            if !filter || properties::own(rt, storage, original)?.is_some_and(OwnProperty::enumerable) {
                list::append(rt, out, key)?;
            }
            Ok(())
        };
        if array.is_none() {
            super::object_literal::visit_dict_keys(rt, storage, false, append)?;
        } else {
            // A typed array's expando dictionary cannot contain a canonical array index.
            let mut cursor = 0;
            while let Some((key, _)) = dict::next_item(storage, &mut cursor) {
                if key.is_str() {
                    append(rt, key, key)?;
                }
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
