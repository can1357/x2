//! JavaScript's descriptors over the ordinary Python dict data entries.
//!
//! Only objects using descriptors, non-extensibility, or a prototype override on an exact
//! dict allocate metadata. `JsProtoDict`s keep their `[[Prototype]]` in [`PROTO_FIELD`],
//! which compiled prototype-link guards read. Accessor keys occupy a normal dict entry so
//! their order relative to data keys is preserved, but Python sees only its raw value
//! (initially `undefined`), never an accessor invocation.

use abi::{RootSlots, Value, rooted};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::typeobj::Type;
use objects::{BuiltinType, Gc, PyResult, Rt, instance};

use crate::registry::StateKey;

use super::ops_helpers::{MAX_CHAIN, get_prop, has_property, js_truthy, property_index};
use super::{
    JS_FUNCTION_PROTO_KEY, JS_NUMBER_PROTO_KEY, JS_OBJECT_PROTO_KEY,
    JS_STRING_PROTO_KEY, PROTO_FIELD, call_this, int_value, is_callable, is_js_object,
    is_proto_dict, js_strict_eq, js_to_string, name, new_proto_dict_rt, put,
    state_rt, symbols, type_error,
};

pub(super) const ENUMERABLE: u32 = 1;
pub(super) const CONFIGURABLE: u32 = 2;
pub(super) const WRITABLE: u32 = 4;
pub(super) const ACCESSOR: u32 = 8;
/// With [`ACCESSOR`], in a descriptor table only: a lazy data property ([`define_lazy`]),
/// whose entry is a placeholder and whose descriptor holds the function computing its value
/// in the getter's place. Every reader that decodes the table without [`own`] already
/// declines an accessor, so only [`own`] (which every reflection, store and read of the key
/// reaches) needs to know: it computes the value and leaves an ordinary data property.
const LAZY: u32 = 16;
const DEFAULT: u32 = ENUMERABLE | CONFIGURABLE | WRITABLE;
// JS property keys are strings or symbols and cannot collide with these two entries.
const PROTOTYPE: Value = Value::FALSE;
const NOT_EXTENSIBLE: Value = Value::TRUE;
/// Present in a builtin prototype's metadata: an entry without attributes of its own is a
/// non-enumerable writable configurable data property (a builtin method) rather than an
/// ordinary one. Such metadata holds no accessor, so raw reads of the dict stay valid and
/// the caches accept it ([`raw_readable`]). An immediate integer other than 0 and 1 (which
/// equal the two `bool` entries above) that `dict::lookup_fast` hashes.
fn hidden() -> Value {
    int_value(2)
}
/// Metadata key of an object a function keeps for its earlier generator objects: a
/// generator function's original `prototype` ([`stash`]).
fn stash_key() -> Value {
    int_value(3)
}

/// Keeps `value` in `target`'s metadata, invisible to the property model.
pub(super) fn stash(rt: &mut Rt, target: Gc<Dict>, value: Value) -> PyResult<()> {
    let data = metadata(rt, target)?;
    metadata_set(rt, target, data, stash_key(), value)
}

/// The value [`stash`] kept in `target`'s metadata, if any.
pub(super) fn stashed(rt: &Rt, target: Gc<Dict>) -> Option<Value> {
    dict::lookup_fast(rt, dict::metadata(target)?, stash_key()).flatten()
}
const HIDDEN_FLAGS: u32 = WRITABLE | CONFIGURABLE;

/// The result of an ordinary internal method that can refuse: `Err` holds the `TypeError`
/// message a strict caller (`=`, `delete`, `Object.defineProperty`) throws, while `Reflect`
/// answers `false`.
pub(super) type Outcome = Result<(), &'static str>;

/// The refusal of `[[SetPrototypeOf]]` on an object that is not extensible; the callers that
/// throw word it as node does ([`set_prototype_error`]).
pub(super) const REFUSED_NOT_EXTENSIBLE: &str = "Object is not extensible";

/// The `TypeError` a refused `[[SetPrototypeOf]]` of `object` throws: `#<Name> is not
/// extensible` for a class instance or a plain object that is not extensible, as node words
/// it, else the refusal's own message.
pub(super) fn set_prototype_error(rt: &mut Rt, object: Value, message: &'static str) -> objects::Raised {
    if message == REFUSED_NOT_EXTENSIBLE {
        if super::class_prototype::ordinary_instance(rt, object) {
            let name = rt.type_of(object).display_name().to_string();
            return type_error(rt, format_args!("#<{name}> is not extensible"));
        }
        if let Some(storage) = Gc::<Dict>::downcast(object)
            && prototype_or_default(rt, storage) == state_rt(rt, &JS_OBJECT_PROTO_KEY)
        {
            return type_error(rt, "#<Object> is not extensible");
        }
    }
    type_error(rt, message)
}

/// Throws an [`Outcome`]'s refusal as a `TypeError`.
pub(super) fn strict(rt: &mut Rt, outcome: Outcome) -> PyResult<()> {
    outcome.map_err(|message| type_error(rt, message))
}

/// The three attributes of an ordinary property descriptor.
#[derive(Clone, Copy)]
pub(super) struct Attributes {
    pub(super) writable: bool,
    pub(super) enumerable: bool,
    pub(super) configurable: bool,
}

impl Attributes {
    const fn bits(self) -> u32 {
        ((self.writable as u32) * WRITABLE)
            | ((self.enumerable as u32) * ENUMERABLE)
            | ((self.configurable as u32) * CONFIGURABLE)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Property {
    flags: u32,
    value: Value,
    getter: Value,
    setter: Value,
}

impl Property {
    pub(super) const fn data(
        value: Value,
        writable: bool,
        enumerable: bool,
        configurable: bool,
    ) -> Self {
        Self {
            flags: (writable as u32) * WRITABLE
                | (enumerable as u32) * ENUMERABLE
                | (configurable as u32) * CONFIGURABLE,
            value,
            getter: Value::UNDEFINED,
            setter: Value::UNDEFINED,
        }
    }

    /// An accessor property; an absent half is `undefined`.
    pub(super) const fn accessor_pair(
        getter: Value,
        setter: Value,
        enumerable: bool,
        configurable: bool,
    ) -> Self {
        Self {
            flags: ACCESSOR | (enumerable as u32) * ENUMERABLE | (configurable as u32) * CONFIGURABLE,
            value: Value::UNDEFINED,
            getter,
            setter,
        }
    }

    /// A property from its attribute bits ([`ENUMERABLE`], [`CONFIGURABLE`], [`WRITABLE`],
    /// [`ACCESSOR`]) and fields; an accessor's `value` and a data property's halves are unused.
    pub(super) const fn from_parts(flags: u32, value: Value, getter: Value, setter: Value) -> Self {
        Self { flags, value, getter, setter }
    }

    /// The attribute bits.
    pub(super) const fn flags(self) -> u32 {
        self.flags
    }

    /// This property with the attribute bits `flags` (the kind bit [`ACCESSOR`] included).
    pub(super) const fn with_flags(self, flags: u32) -> Self {
        Self { flags, ..self }
    }

    pub(super) const fn enumerable(self) -> bool {
        self.flags & ENUMERABLE != 0
    }

    pub(super) const fn accessor(self) -> bool {
        self.flags & ACCESSOR != 0
    }

    pub(super) const fn configurable(self) -> bool {
        self.flags & CONFIGURABLE != 0
    }

    pub(super) const fn writable(self) -> bool {
        self.flags & WRITABLE != 0
    }

    /// The value of a data property (`undefined` for an accessor).
    pub(super) const fn value(self) -> Value {
        self.value
    }

    /// The getter of an accessor property (`undefined` when absent or for data).
    pub(super) const fn getter(self) -> Value {
        self.getter
    }

    /// The setter of an accessor property (`undefined` when absent or for data).
    pub(super) const fn setter(self) -> Value {
        self.setter
    }

    /// `[[Get]]` of this already located property; an inherited getter sees `receiver`.
    pub(super) fn read(self, rt: &mut Rt, receiver: Value) -> PyResult<Value> {
        if !self.accessor() {
            return Ok(self.value);
        }
        if self.getter.is_undefined() {
            return Ok(Value::UNDEFINED);
        }
        // The getter can delete its own descriptor, the only other reference to it.
        rooted(rt, 2, |rt, roots| {
            roots.set(0, self.getter);
            roots.set(1, receiver);
            call_this(rt, self.getter, receiver, &[])
        })
    }

    /// `FromPropertyDescriptor`.
    pub(super) fn reflect(self, rt: &mut Rt) -> PyResult<Value> {
        static DATA: super::StateKey = super::StateKey::new("js.DataDescriptor.template");
        static ACCESSOR_TEMPLATE: super::StateKey = super::StateKey::new("js.AccessorDescriptor.template");
        let (slot, names, first, second) = if self.accessor() {
            (&ACCESSOR_TEMPLATE, ["get", "set"], self.getter, self.setter)
        } else {
            (&DATA, ["value", "writable"], self.value, Value::from_bool(self.writable()))
        };
        rooted(rt, 2, |rt, roots| {
            roots.set(0, first);
            roots.set(1, second);
            let mut template = state_rt(rt, slot);
            if template.is_unbound() {
                let keys = [name(rt, names[0])?, name(rt, names[1])?, name(rt, "enumerable")?, name(rt, "configurable")?];
                template = dict::literal_template(rt, keys.into_iter())?;
                super::vm_of(rt).set_state(slot, template);
            }
            let template = Gc::<dict::FrozenDict>::downcast(template).expect("descriptor template");
            dict::from_literal_template(rt, template, &[
                roots[0], roots[1], Value::from_bool(self.enumerable()), Value::from_bool(self.configurable()),
            ])
        })
    }
}

/// The descriptor table may grow during the write and an allocation observer can
/// reenter JS. Also retire a proof learned during that callback, after publication.
pub(super) fn metadata_set(rt: &mut Rt, target: Gc<Dict>, data: Gc<Dict>, key: Value, value: Value) -> PyResult<()> {
    let data = if dict::metadata_shared(target) { own_metadata(rt, target)? } else { data };
    let result = dict::setitem(rt, data, key, value);
    if key.is_str() && target.keys_version.get() != 0 && result.is_ok() {
        // Even a proof recorded after the pre-write invalidation, but before
        // publication of a newly allocated descriptor, must miss.
        dict::invalidate_keys_metadata(rt, target);
    }
    target.shape.forget_plain_table();
    result
}

/// The descriptor table of an accessor literal that shared its template's
/// ([`dict::metadata_shared`]), after giving it a copy of its own to write: the receiver
/// leaves the shared layout, as it does when its keys change.
fn own_metadata(rt: &mut Rt, target: Gc<Dict>) -> PyResult<Gc<Dict>> {
    dict::own_metadata(rt, target)?;
    Ok(dict::metadata(target).expect("an accessor literal keeps its descriptors"))
}

/// The getter and setter (`undefined` when absent) an accessor entry's own value word
/// holds when its descriptor is the bare attributes (an object literal's accessor,
/// [`define_accessors`], or one defined on a compact object, [`share_accessor`]): the
/// getter itself, or a pair when there is a setter.
#[inline(always)]
fn slot_halves(raw: Value) -> (Value, Value) {
    match Gc::<Tuple>::exact(raw) {
        Some(pair) if tuple::len(pair) == 2 => (tuple::item(pair, 0), tuple::item(pair, 1)),
        _ => (raw, Value::UNDEFINED),
    }
}

/// The value word of the string `key` of `target` as stored: an accessor's halves when its
/// descriptor is the bare attributes ([`slot_accessor`]), which ordinary reads of the entry
/// show as `undefined` (`dict::slot_word`).
#[inline]
fn slot_word(rt: &Rt, target: Gc<Dict>, key: Value) -> Option<Value> {
    let index = u32::try_from(dict::find_fast(rt, target, key)??).ok()?;
    // SAFETY: the probe just found this live entry.
    Some(unsafe { dict::slot_word(target, index) })
}

/// Whether the descriptor `info` is the attributes of an accessor whose halves are in the
/// entry's own value word ([`slot_halves`]).
#[inline(always)]
fn slot_accessor(info: Value) -> bool {
    info.is_int() && info.as_int() as u32 & ACCESSOR != 0
}

fn metadata(rt: &mut Rt, target: Gc<Dict>) -> PyResult<Gc<Dict>> {
    if dict::metadata_shared(target) {
        return own_metadata(rt, target);
    }
    if let Some(existing) = dict::metadata(target) {
        // The caller may write arbitrary descriptor or prototype state to this table.
        if target.shape.strings() != 0 || target.shape.plain_table() {
            dict::invalidate_keys_metadata(rt, target);
        }
        return Ok(existing);
    }
    let data = dict::new(rt)?;
    // Materializing an inline literal allocates while `data` is otherwise unreachable.
    rooted(rt, 1, |rt, roots| {
        roots.set(0, data);
        let data = Gc::<Dict>::exact(data).expect("fresh dict");
        dict::set_metadata(rt, target, data)?;
        Ok(data)
    })
}

/// JS dictionaries (exact dicts and `JsProtoDict`s) learn shape transitions; Python dict
/// subclasses keep their ordinary raw mapping writes.
fn is_js_dict(rt: &Rt, value: Value) -> bool {
    Gc::<Dict>::exact(value).is_some() || is_proto_dict(rt, value)
}

/// Writes one data entry after JS semantics selected an own-property store.
pub(super) fn store_js(rt: &mut Rt, target: Gc<Dict>, key: Value, value: Value) -> PyResult<()> {
    if is_js_dict(rt, target.value(rt)) {
        dict::set_js_property(rt, target, key, value)
    } else {
        dict::setitem(rt, target, key, value)
    }
}

pub(super) fn key(rt: &mut Rt, input: Value) -> PyResult<Value> {
    if input.is_str() || symbols::is_symbol(rt, input) {
        return Ok(input);
    }
    let primitive = super::ops_helpers::to_primitive(rt, input, super::ops_helpers::PrimitiveHint::String)?;
    if symbols::is_symbol(rt, primitive) {
        Ok(primitive)
    } else {
        js_to_string(rt, primitive)
    }
}

/// The ordered keys of a small all-string dictionary. An out-of-order integer index
/// leaves sorting to the general `OwnPropertyKeys` path.
pub fn small_string_keys(map: Gc<Dict>, out: &mut [Value]) -> Option<usize> {
    let count = dict::len(map);
    let mut cursor = 0;
    let mut previous = None;
    let mut named = false;
    for slot in out.get_mut(..count)? {
        let (key, _) = dict::next_item(map, &mut cursor)?;
        let text = Gc::<Str>::exact(key)?;
        if let Some(index) = property_index(text) {
            if named || previous.is_some_and(|last| index < last) {
                return None;
            }
            previous = Some(index);
        } else {
            named = true;
        }
        *slot = key;
    }
    Some(count)
}

/// Ordinary storage whose raw string keys are exactly the visible properties. Host
/// globals and builtin prototypes can also expose virtual keys outside their storage.
pub fn own_string_storage(rt: &Rt, object: Value) -> Option<Gc<Dict>> {
    let Some(map) = super::exact_property_dict(rt, object) else {
        return super::reflected_instance_storage(rt, object);
    };
    if !dict::has_only_exact_str_keys(&map) { return None; }
    (object != state_rt(rt, &super::JS_BUILTINS_KEY)
        && super::control::prototype_iterator_slot(rt, map).is_none()).then_some(map)
}

pub(super) fn small_key_list(rt: &mut Rt, object: Value) -> PyResult<Option<Gc<List>>> {
    let Some(map) = own_string_storage(rt, object) else { return Ok(None) };
    let mut keys = [Value::NONE; 16];
    let Some(count) = small_string_keys(map, &mut keys) else { return Ok(None) };
    Ok(Gc::<List>::exact(list::from_slice(rt, &keys[..count])?))
}

/// The explicit `[[Prototype]]`, including `null`: an exact dict's metadata override, else
/// a `JsProtoDict`'s field. `None` means `Object.prototype`.
pub(super) fn prototype(rt: &Rt, target: Gc<Dict>) -> Option<Value> {
    // A template's shared descriptors name accessors only: an override is written to a
    // receiver's own copy (`metadata_set`).
    if let Some(data) = dict::metadata(target)
        && !dict::metadata_shared(target)
        && let Some(proto) = dict::lookup_fast(rt, data, PROTOTYPE).flatten()
    {
        return Some(proto);
    }
    let value = target.value(rt);
    if value.is_dict() || !is_proto_dict(rt, value) {
        return None;
    }
    Some(match instance::field(rt, value, PROTO_FIELD) {
        proto if proto.is_unbound() => Value::NONE,
        proto => proto,
    })
}

/// The storage of `object` and the entry index and value of its own `key` (`None` when absent)
/// when `object[key] = (object[key] ?? 0) + 1` (or `|| 0`) is one counter step on it: an exact
/// JS object (a plain dict, or a `JsProtoDict` such as a null-prototype object) without
/// watchers, an exact string key that is no lazy global, a present `key` that is writable
/// data holding an int one less than an int, an absent `key` found nowhere on the prototype
/// chain (every link an exact JS object) of an extensible object. `None` otherwise.
#[inline]
fn counter_plan(rt: &mut Rt, object: Value, key: Value) -> Option<(Gc<Dict>, Option<(usize, Value)>)> {
    let storage = super::exact_js_dict(rt, object)?;
    Gc::<Str>::exact(key)?;
    if dict::watchers(storage) != 0 {
        return None;
    }
    if dict::metadata(storage).is_some() {
        descriptor_table(rt, storage, Some(key))?;
    }
    match dict::find_fast(rt, storage, key)? {
        Some(index) => {
            // SAFETY: `find_fast` just resolved this live entry.
            let value = unsafe { dict::value_at(storage, index as u32) };
            (value.is_int() && Value::int(value.as_int() + 1).is_some()).then_some((storage, Some((index, value))))
        }
        None => {
            // A global the builtins load lazily is absent until first read.
            if !extensible(rt, storage) || super::lazy_globals::pending(rt, object, key) {
                return None;
            }
            let mut link = prototype_or_default(rt, storage);
            for _ in 0..MAX_CHAIN {
                if link.is_none() {
                    return Some((storage, None));
                }
                let map = super::exact_js_dict(rt, link)?;
                if dict::lookup_fast(rt, map, key)?.is_some() {
                    return None;
                }
                link = prototype_or_default(rt, map);
            }
            None
        }
    }
}

/// Whether [`data_increment`] takes a step on `object` at `key` now.
pub fn data_increment_accepts(rt: &mut Rt, object: Value, key: Value) -> bool {
    counter_plan(rt, object, key).is_some()
}

/// One counter step of `object[key] = (object[key] ?? 0) + 1` (or `|| 0`): an own int value
/// plus one, or a new own data property of 1 for a key the object and its prototypes lack,
/// as the read, the addition and the store leave the object; the new count. `None`, with
/// nothing changed, where the idiom could do anything else ([`counter_plan`]).
///
/// # Errors
/// Allocation failure of an added property.
pub fn data_increment(rt: &mut Rt, object: Value, key: Value) -> Option<PyResult<Value>> {
    let (storage, present) = counter_plan(rt, object, key)?;
    match present {
        Some((index, value)) => {
            let count = Value::int(value.as_int() + 1)?;
            // SAFETY: `counter_plan` resolved this live entry of the unwatched dict just now,
            // and nothing ran since; the count is an immediate int.
            unsafe { dict::set_value_at_unwatched(storage, index as u32, count) };
            Some(Ok(count))
        }
        None => {
            let one = Value::int(1).expect("small int");
            Some(dict::set_js_fast(rt, storage, key, one)?.map(|()| one))
        }
    }
}

/// The next object examined during ordinary dictionary property lookup.
pub(super) fn prototype_or_default(rt: &Rt, target: Gc<Dict>) -> Value {
    let default = state_rt(rt, &JS_OBJECT_PROTO_KEY);
    if default == target.value(rt) {
        Value::NONE
    } else {
        prototype(rt, target).unwrap_or(default)
    }
}

/// `OrdinaryObjectCreate(proto)`: a plain dict for `Object.prototype`, else a `JsProtoDict`,
/// so neither needs metadata and both keep the native shape routes.
pub(super) fn create(rt: &mut Rt, proto: Value) -> PyResult<Value> {
    if !proto.is_none() && !is_js_object(proto) {
        return Err(type_error(rt, "Object prototype may only be an Object or null"));
    }
    if proto == state_rt(rt, &JS_OBJECT_PROTO_KEY) {
        return dict::new(rt);
    }
    new_proto_dict_rt(rt, proto)
}

/// `OrdinarySetPrototypeOf`'s cycle check: whether `proto` can become the `[[Prototype]]` of
/// `object`, i.e. the chain from `proto` does not reach `object`. Every link is an ordinary
/// `[[GetPrototypeOf]]` (dicts, class instances and their views, classes, functions, arrays,
/// native receivers), which runs no guest code; a proxy ends the walk unqueried.
pub(super) fn ordinary_chain_accepts(rt: &mut Rt, object: Value, proto: Value) -> PyResult<bool> {
    rooted(rt, 2, |rt, roots| {
        roots.set(0, object);
        roots.set(1, proto);
        for _ in 0..MAX_CHAIN {
            let next = roots[1];
            if next == roots[0] {
                return Ok(false);
            }
            if next.is_none() || !is_js_object(next) || super::proxy::is_proxy(rt, next) {
                return Ok(true);
            }
            let parent = match Gc::<Dict>::downcast(next) {
                Some(map) => prototype_or_default(rt, map),
                None => object_prototype(rt, next)?,
            };
            roots.set(1, parent);
        }
        Ok(false)
    })
}

/// `[[SetPrototypeOf]]`. A `JsProtoDict` keeps its representation: its field is what the
/// compiled prototype-link guard compares. Exact dicts record an override in metadata,
/// which excludes them from native shape routes.
pub(super) fn set_prototype(rt: &mut Rt, target: Gc<Dict>, value: Value) -> PyResult<()> {
    let outcome = try_set_prototype(rt, target, value)?;
    strict(rt, outcome)
}

/// [`set_prototype`] that reports a refused change (a non-extensible object, a cycle).
/// A non-object `value` still throws.
pub(super) fn try_set_prototype(rt: &mut Rt, target: Gc<Dict>, value: Value) -> PyResult<Outcome> {
    if !value.is_none() && !is_js_object(value) {
        return Err(type_error(
            rt,
            "Object prototype may only be an Object or null",
        ));
    }
    let default = state_rt(rt, &JS_OBJECT_PROTO_KEY);
    if prototype_or_default(rt, target) == value {
        return Ok(Ok(()));
    }
    if target.value(rt) == default || !extensible(rt, target) {
        return Ok(Err(REFUSED_NOT_EXTENSIBLE));
    }
    let target_value = target.value(rt);
    let accepts = rooted(rt, 2, |rt, roots| {
        roots.set(0, target_value);
        roots.set(1, value);
        ordinary_chain_accepts(rt, target_value, value)
    })?;
    if !accepts { return Ok(Err("Cyclic __proto__ value")); }
    if is_proto_dict(rt, target_value) {
        instance::set_field(rt, target_value, PROTO_FIELD, value);
        return Ok(Ok(()));
    }
    // Caches accepting the dict (`raw_readable`) guard its keys version.
    dict::invalidate_keys_version(rt, target);
    let data = metadata(rt, target)?;
    metadata_set(rt, target, data, PROTOTYPE, value)?;
    // Replacing an override keeps the table's keys: its keys version, which compiled
    // prototype walks guard in place of the override's identity, must change anyway.
    dict::invalidate_keys_version(rt, data);
    Ok(Ok(()))
}

/// See [`super::descriptor_table`].
pub(super) fn descriptor_table(
    rt: &Rt,
    storage: Gc<Dict>,
    key: Option<Value>,
) -> Option<(Gc<Dict>, Option<Value>)> {
    let data = dict::metadata(storage)?;
    let proto = dict::lookup_fast(rt, data, PROTOTYPE)?;
    // An attribute entry of `key` that keeps it writable data (only its enumerability or
    // configurability differ) changes nothing a read or a store sees; changing any entry
    // changes the dict's keys version, which the caller guards with the table's.
    if let Some(key) = key
        && dict::lookup_fast(rt, data, key)?.is_some_and(|info| !writable_info(info))
    {
        return None;
    }
    Some((data, proto))
}

/// An attribute entry proving an ordinary writable data property.
fn writable_info(info: Value) -> bool {
    info.is_int() && info.as_int() as u32 & (WRITABLE | ACCESSOR) == WRITABLE
}

/// String names on a prototype that can intercept a store: none or a single
/// spelling, or `None` if a table probe is needed. For a recorder holding the
/// prototype's keys version, not for scanning at every write. Symbols and the
/// private metadata keys cannot equal a JS string.
pub fn named_write_exception(target: Gc<Dict>) -> Option<Option<Gc<Str>>> {
    let mut exception = None;
    if let Some(data) = dict::metadata(target) {
        let mut cursor = 0;
        while let Some((key, info)) = dict::next_item(data, &mut cursor) {
            if let Some(text) = Gc::<Str>::exact(key) && !writable_info(info) {
                if exception.is_some() { return None; }
                exception = Some(text);
            }
        }
    }
    Some(exception)
}

pub(super) fn extensible(rt: &Rt, object: Gc<Dict>) -> bool {
    dict::metadata(object).is_none_or(|data| {
        dict::lookup_fast(rt, data, NOT_EXTENSIBLE)
            .flatten()
            .is_none()
    })
}

pub(super) fn prevent_extensions(rt: &mut Rt, object: Gc<Dict>) -> PyResult<()> {
    // Caches accepting the dict (`raw_readable`) guard its keys version.
    dict::invalidate_keys_version(rt, object);
    let data = metadata(rt, object)?;
    metadata_set(rt, object, data, NOT_EXTENSIBLE, Value::TRUE)
}

/// Ordinary `[[GetPrototypeOf]]` of any value that is not a proxy (`Object.getPrototypeOf`
/// after `ToObject`): class instances and classes through their class protocol, dicts
/// through their prototype link, the builtin values through their prototype objects.
pub(super) fn object_prototype(rt: &mut Rt, object: Value) -> PyResult<Value> {
    if let Some(proto) = super::native_expando::prototype_override(rt, object) {
        return Ok(proto);
    }
    if super::arguments::items(rt, object).is_some() {
        return Ok(state_rt(rt, &JS_OBJECT_PROTO_KEY));
    }
    if let Some(proto) = super::typed_array::prototype_override(rt, object) {
        return Ok(proto);
    }
    if let Some(items) = super::js_array(rt, object) {
        return super::array_props::array_prototype(rt, items);
    }
    if let Some(proto) = super::iterators::generator_prototype(rt, object)? {
        return Ok(proto);
    }
    if let Some(proto) = super::class_prototype::get_prototype_of(rt, object)? {
        return Ok(proto);
    }
    if let Some(proto) = super::iterators::instance_proto(rt, object) {
        return Ok(proto);
    }
    if let Some(storage) = Gc::<Dict>::downcast(object) {
        return Ok(prototype_or_default(rt, storage));
    }
    if let Some(function) = super::function_props::js_function(object) {
        return Ok(super::function_props::prototype(rt, function));
    }
    if let Some(ty) = Gc::<Type>::downcast(object) {
        // `Array` is a `list` subtype (so classes extending it make lists); its prototype
        // is `Function.prototype` all the same.
        if let Some(base) = ty.base.get()
            && base != rt.ty(BuiltinType::Object)
            && base != rt.ty(BuiltinType::Exception)
            && base != rt.ty(BuiltinType::List)
        {
            return Ok(base.value(rt));
        }
        return Ok(state_rt(rt, &JS_FUNCTION_PROTO_KEY));
    }
    if super::bigint::integer(object).is_some() {
        return Ok(super::bigint::prototype(rt));
    }
    if object.is_bool() {
        return Ok(state_rt(rt, &super::globals::JS_BOOLEAN_PROTO_KEY));
    }
    if let Some(proto) = super::globals::wrapper_proto(rt, object) {
        return Ok(proto);
    }
    let key = if object.is_str() {
        &JS_STRING_PROTO_KEY
    } else if object.is_int() || object.is_float() {
        &JS_NUMBER_PROTO_KEY
    } else if is_callable(rt, object) {
        &JS_FUNCTION_PROTO_KEY
    } else {
        return Ok(rt.type_of(object).value(rt));
    };
    Ok(state_rt(rt, key))
}

/// Ordinary `[[SetPrototypeOf]]` of any JS value that is not a proxy, reporting a refusal.
/// A class instance changes class when `proto` is another class's prototype and both lay
/// out their instances alike.
pub(super) fn object_set_prototype(rt: &mut Rt, object: Value, proto: Value) -> PyResult<Outcome> {
    // An instance of a builtin with a native layout (`Map`, `Set`, `Date`, `Promise`, an error,
    // an arguments object, an iterator, a generator, a native function …, or of a class
    // extending one) keeps the override with its own properties.
    if super::native_expando::holds_prototype(rt, object) && !super::typed_array::is_buffer_family(object) {
        if object_prototype(rt, object)? == proto { return Ok(Ok(())); }
        // An arguments object first publishes its elements, `length` and `callee` there.
        let storage = match super::arguments::items(rt, object) {
            Some(items) => super::arguments::materialize(rt, object, items)?,
            None => super::native_props::materialize(rt, object)?.expect("a native receiver's property table"),
        };
        if !extensible(rt, storage) { return Ok(Err(REFUSED_NOT_EXTENSIBLE)); }
        if !ordinary_chain_accepts(rt, object, proto)? { return Ok(Err("Cyclic __proto__ value")); }
        override_prototype(rt, storage, proto)?;
        return Ok(Ok(()));
    }
    if let Some(storage) = Gc::<Dict>::downcast(object) {
        return try_set_prototype(rt, storage, proto);
    }
    if let Some(function) = super::function_props::js_function(object) {
        return super::function_props::set_prototype(rt, function, proto);
    }
    // An array, or an instance of a class extending `Array`.
    if let Some(items) = super::js_array(rt, object) {
        return super::array_props::set_prototype(rt, items, proto);
    }
    if let Some(outcome) = super::typed_array::set_prototype(rt, object, proto)? {
        return Ok(outcome);
    }
    if let Some(outcome) = super::class_prototype::set_prototype(rt, object, proto)? {
        return Ok(outcome);
    }
    if let Some(outcome) = super::class_prototype::set_instance_prototype(rt, object, proto)? {
        return Ok(outcome);
    }
    if object_prototype(rt, object)? == proto {
        return Ok(Ok(()));
    }
    if !super::is_js_object(object) {
        return Ok(Ok(()));
    }
    if let Some(class) = super::class_prototype::class_of_prototype(rt, proto)? {
        let key = name(rt, "__class__")?;
        let target = class.value(rt);
        return match objects::attribute::setattr(rt, object, key, target) {
            Ok(()) => Ok(Ok(())),
            Err(_) if rt.catch(objects::Exc::TypeError) => Ok(Err("Object.setPrototypeOf cannot change the prototype of this object")),
            Err(raised) => Err(raised),
        };
    }
    Ok(Err("Object.setPrototypeOf cannot change the prototype of this object"))
}

/// Ordinary `[[IsExtensible]]` of any JS value that is not a proxy.
pub(super) fn object_extensible(rt: &Rt, object: Value) -> bool {
    if let Some(extensible) = super::class_prototype::is_extensible(rt, object) {
        return extensible;
    }
    if let Some(function) = super::function_props::js_function(object) {
        return super::function_props::extensible(rt, function);
    }
    if let Some(items) = super::js_array(rt, object) {
        return super::array_props::is_extensible(rt, items);
    }
    if let Some(extensible) = super::typed_array::is_extensible(rt, object) {
        return extensible;
    }
    match Gc::<Dict>::downcast(object).or_else(|| super::native_props::storage(rt, object)) {
        Some(storage) => extensible(rt, storage),
        None => is_js_object(object),
    }
}

/// Ordinary `[[PreventExtensions]]` of any JS value that is not a proxy: whether the object
/// is non-extensible afterwards.
pub(super) fn object_prevent_extensions(rt: &mut Rt, object: Value) -> PyResult<bool> {
    if super::class_prototype::prevent_extensions(rt, object)?.is_some() {
        return Ok(true);
    }
    if let Some(function) = super::function_props::js_function(object) {
        super::function_props::prevent_extensions(rt, function)?;
        return Ok(true);
    }
    if let Some(items) = super::js_array(rt, object) {
        super::array_props::prevent_extensions(rt, items)?;
        return Ok(true);
    }
    if let Some(result) = super::typed_array::prevent_extensions(rt, object)? {
        return Ok(result);
    }
    if let Some(storage) = Gc::<Dict>::downcast(object) {
        prevent_extensions(rt, storage)?;
    } else if let Some(storage) = super::native_props::materialize(rt, object)? {
        prevent_extensions(rt, storage)?;
    }
    Ok(true)
}

/// Marks `target` (a builtin prototype or namespace) so that its entries without attributes
/// of their own are non-enumerable.
pub(super) fn hide_entries(rt: &mut Rt, target: Gc<Dict>) -> PyResult<()> {
    let data = metadata(rt, target)?;
    metadata_set(rt, target, data, hidden(), Value::TRUE)
}

/// Whether raw reads of `target`'s entries mean what they say despite its metadata: no
/// accessor and no `[[Prototype]]` override (attributes such as non-enumerability or a
/// builtin prototype's non-writable `length` change nothing a read sees). Every change of
/// the metadata changes the dict's keys version, which the caches accepting it guard.
#[inline]
pub fn raw_readable(rt: &Rt, target: Gc<Dict>) -> bool {
    target.shape.plain_table() || dict::metadata(target).is_none()
        || metadata_entries_all(rt, target, |flags| flags & ACCESSOR == 0)
}

/// The getter of the own accessor `key` (a string) of the exact JS dict `object`: what its
/// `[[Get]]` calls with `object` as `this` (`undefined` for an accessor without one). `None`
/// for data, absence, another key or receiver, or a table needing a slow lookup. Runs no
/// guest code; the trace's own-getter read checks it at every execution.
pub fn own_getter(rt: &Rt, object: Value, key: Value) -> Option<Value> {
    let target = super::exact_js_dict(rt, object)?;
    if !key.is_str() {
        return None;
    }
    let data = dict::metadata(target)?;
    let info = dict::lookup_fast(rt, data, key)??;
    if slot_accessor(info) {
        return Some(slot_halves(slot_word(rt, target, key)?).0);
    }
    dict::lookup_fast(rt, target, key)??;
    let fields = Gc::<Tuple>::exact(info)?;
    if tuple::item(fields, 0).as_int() as u32 & (ACCESSOR | LAZY) != ACCESSOR {
        return None;
    }
    Some(tuple::item(fields, 1))
}

/// What the value word of an own string key holds on an object sharing its layout's
/// descriptors ([`shared_slot`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharedWord {
    /// A data property's value.
    Data,
    /// An accessor without a setter: its getter function.
    Getter,
    /// An accessor's `(getter, setter)` tuple.
    Pair,
}

/// Where compiled code finds an own string key of an object without a lookup.
#[derive(Clone, Copy, Debug)]
pub struct SharedSlot {
    /// The object's layout (`dict::shared_layout_owner`), which fixes the fields below.
    pub owner: Value,
    /// Whether every object of the layout keeps its value words inline
    /// (`dict::shared_layout_inline`); else each has them inline or in a buffer.
    pub inline: bool,
    /// The key's entry, whose value word the object holds inline or in its buffer.
    pub index: u32,
    /// What that word is.
    pub word: SharedWord,
}

/// The [`SharedSlot`] of the own string `key` of `object`, an exact dict other than the
/// global object that still shares its layout's descriptors. `None` for any other object
/// or key, or an accessor without a getter function in its word (its read is `undefined`).
pub fn shared_slot(rt: &Rt, object: Value, key: Value) -> Option<SharedSlot> {
    let target = Gc::<Dict>::exact(object)?;
    let owner = dict::shared_layout_owner(target)?;
    let data = dict::metadata(target)?;
    if !key.is_str() || object == state_rt(rt, &super::JS_BUILTINS_KEY) {
        return None;
    }
    let info = dict::lookup_fast(rt, data, key)?;
    let index = u32::try_from(dict::find_fast(rt, target, key)??).ok()?;
    let word = match info {
        Some(info) if slot_accessor(info) => {
            // SAFETY: the probe just found this live entry.
            let raw = unsafe { dict::slot_word(target, index) };
            match Gc::<Tuple>::exact(raw) {
                Some(pair) if tuple::len(pair) == 2 => SharedWord::Pair,
                _ => {
                    Gc::<crate::function::Function>::exact(raw)?;
                    SharedWord::Getter
                }
            }
        }
        Some(info) if !info.is_int() => return None,
        _ => SharedWord::Data,
    };
    Some(SharedSlot { owner, inline: dict::shared_layout_inline(owner), index, word })
}

/// The getter a read of `object.key` calls with `object` as `this` when a read can run it as
/// a frame above ([`frame_getter`]): an own accessor's ([`own_getter`]), or one inherited
/// from the object's prototype ([`proto_holder`]). The interpreter enters it there
/// (`ops::js::JS_GET_PROP`), which a trace then records inline.
pub fn read_js_getter(rt: &Rt, object: Value, key: Value) -> Option<Gc<crate::function::Function>> {
    let getter = own_getter(rt, object, key).or_else(|| {
        let holder = proto_holder(rt, object, key)?;
        own_getter(rt, holder.value(rt), key)
    })?;
    frame_getter(getter)
}

/// The prototype an ordinary read of `object.key` goes on to: `object` is an exact
/// `JsProtoDict` (`Object.create(proto)`) without an own `key` and its prototype is an exact
/// dict other than the global object. Everything is read from the live objects, so a caller
/// that then proves `key` on the holder ([`DataProof`], [`GetterProof`]) retains nothing: an
/// own `key` gained, a prototype replaced or a holder redefined all show at the next call.
/// Runs no guest code.
#[inline]
pub fn proto_holder(rt: &Rt, object: Value, key: Value) -> Option<Gc<Dict>> {
    let ty = super::type_rt(rt, &super::JS_PROTO_DICT_TYPE)?;
    if !object.is_obj() || rt.type_of(object).as_ptr() != ty.as_ptr() || !key.is_str() {
        return None;
    }
    let storage = Gc::<Dict>::downcast(object)?;
    // A `JsProtoDict` keeps its prototype in its field; decline a table that says otherwise.
    if let Some(data) = dict::metadata(storage)
        && dict::lookup_fast(rt, data, PROTOTYPE) != Some(None)
    {
        return None;
    }
    // An object made by `Object.create` and given nothing of its own has no key to probe.
    if dict::len(storage) != 0 && dict::find_fast(rt, storage, key) != Some(None) {
        return None;
    }
    let proto = instance::field(rt, object, PROTO_FIELD);
    let holder = Gc::<Dict>::exact(proto)?;
    (proto != state_rt(rt, &super::JS_BUILTINS_KEY)).then_some(holder)
}

/// `getter` when it is a JS function a read can run as a frame above with
/// [`getter_args`]: one whose only parameter is `this`, or one that takes nothing and never
/// reads `this` (an arrow function, or a getter whose body does not mention it).
#[inline]
pub fn frame_getter(getter: Value) -> Option<Gc<crate::function::Function>> {
    use compiler::CodeFlags;
    let function = Gc::<crate::function::Function>::exact(getter)?;
    let code = function.code();
    // A frame pushed with the arguments alone binds no `arguments` object or `new.target`,
    // and a resumable function's call makes its generator or promise instead of a frame.
    if !code.has_flags(CodeFlags::JS)
        || code.has_flags(CodeFlags::VARARGS)
        || code.has_flags(CodeFlags::JS_ARGUMENTS)
        || code.has_flags(CodeFlags::JS_ARGC)
        || code.has_flags(CodeFlags::JS_NEW_TARGET)
        || code.is_resumable()
    {
        return None;
    }
    let accepted = if code.has_flags(CodeFlags::JS_THIS) {
        code.argcount() == 1
    } else {
        // A plain call of no arguments, which the exact-arity entry takes as it stands.
        code.argcount() == 0 && !code.has_flags(CodeFlags::METHOD) && function.fast_arity() == 0
    };
    accepted.then_some(function)
}

/// The arguments the frame of a [`frame_getter`] takes for a read of `receiver`: `this`,
/// unless the getter has no parameter for it.
#[inline]
pub fn getter_args<T>(getter: Gc<crate::function::Function>, receiver: &T) -> &[T] {
    if getter.code().argcount() == 0 { &[] } else { core::slice::from_ref(receiver) }
}

/// What makes a string key of JS storage an own accessor across receivers: a descriptor
/// table literal of the complete key layout `shape` whose entry `position` holds the key's
/// accessor descriptor. Receivers given the same accessors in the same order share it, as
/// [`DataProof`] serves their data properties.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GetterProof {
    shape: u16,
    position: u8,
}

impl GetterProof {
    /// The proof in the low 24 bits of a word, for compiled code's helper arguments.
    #[must_use]
    pub fn to_bits(self) -> u32 {
        u32::from(self.shape) | (u32::from(self.position) << 16)
    }

    /// The proof [`GetterProof::to_bits`] packed.
    #[must_use]
    #[expect(clippy::cast_possible_truncation, reason = "unpacks the fields to_bits packed")]
    pub const fn from_bits(bits: u32) -> Self {
        Self { shape: bits as u16, position: (bits >> 16) as u8 }
    }

    /// The getter (`undefined` for none) of the accessor this proof locates in `target`'s
    /// descriptor table, or `None` when the table has another layout or the entry is no
    /// accessor now. The caller proves the key an own entry of `target`; `raw` reads its
    /// value word, which holds the halves of an object literal's accessor.
    #[inline(always)]
    pub fn getter(self, target: Gc<Dict>, raw: impl FnOnce() -> Option<Value>) -> Option<Value> {
        let data = dict::metadata(target)?;
        if data.shape.get() != self.shape {
            return None;
        }
        // SAFETY: the complete literal shape just matched is the one `position` was
        // resolved on, which fixes the inline value word of that entry.
        let info = unsafe { dict::inline_value_at(data, u32::from(self.position)) };
        let Some(fields) = Gc::<Tuple>::exact(info) else {
            return if slot_accessor(info) { raw().map(|raw| slot_halves(raw).0) } else { None };
        };
        // A lazy data property is no accessor: its compiled read leaves through `own`.
        (tuple::item(fields, 0).as_int() as u32 & (ACCESSOR | LAZY) == ACCESSOR).then(|| tuple::item(fields, 1))
    }
}

/// A [`GetterProof`] that `key` (an exact string) of `target` is an accessor, when its
/// descriptor table is a literal of a complete string key layout.
pub fn getter_proof(rt: &Rt, target: Gc<Dict>, key: Value) -> Option<GetterProof> {
    let data = dict::metadata(target)?;
    let shape = data.shape.get();
    if shape == 0 || !key.is_str() {
        return None;
    }
    let position = u8::try_from(dict::find_fast(rt, data, key)??).ok()?;
    let proof = GetterProof { shape, position };
    proof.getter(target, || slot_word(rt, target, key)).is_some().then_some(proof)
}

/// Whether the present key `key` of JS storage `target` may be an accessor, whose raw entry
/// is a placeholder: a cache reading the entry raw declines it. The keys version pins the
/// answer (every metadata change changes it). Conservative when the descriptor table needs
/// a slow lookup.
pub fn is_accessor(rt: &Rt, target: Gc<Dict>, key: Value) -> bool {
    if key.is_str() && target.shape.plain_table() { return false; }
    let Some(data) = dict::metadata(target) else {
        return false;
    };
    dict::lookup_fast(rt, data, key)
        .is_none_or(|info| info.is_some_and(|info| slot_accessor(info) || (!info.is_int() && !info.is_none())))
}

/// What makes a string key of JS storage a data property across receivers.
///
/// A read cache checks it per object without a lookup ([`data_proof`]): no metadata, or a
/// metadata literal of the complete key layout `shape` (as fresh errors share, holding
/// `message`'s attributes) whose entry `position` holds the key's attributes, or which
/// does not hold the key (`position` [`DataProof::ABSENT`]: the default attributes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataProof {
    shape: u16,
    position: u8,
}

impl DataProof {
    const ABSENT: u8 = u8::MAX;

    /// The proof in the low 24 bits of a word, for compiled code's helper arguments.
    #[must_use]
    pub fn to_bits(self) -> u32 {
        u32::from(self.shape) | (u32::from(self.position) << 16)
    }

    /// The proof [`DataProof::to_bits`] packed.
    #[must_use]
    #[expect(clippy::cast_possible_truncation, reason = "unpacks the fields to_bits packed")]
    pub const fn from_bits(bits: u32) -> Self {
        Self { shape: bits as u16, position: (bits >> 16) as u8 }
    }

    /// Whether the key [`data_proof`] proved for is a data property of `target` too:
    /// `target` has no metadata, or metadata of the proven layout whose entry for the key
    /// (if any) is a data property's attributes now.
    #[inline(always)]
    pub fn holds(self, target: Gc<Dict>) -> bool {
        let Some(data) = dict::metadata(target) else { return true };
        if self.shape == 0 || data.shape.get() != self.shape {
            return false;
        }
        if self.position == Self::ABSENT {
            return true;
        }
        // SAFETY: the complete literal shape just matched is the one `position` was
        // resolved on, which fixes the inline value word of that entry.
        let info = unsafe { dict::inline_value_at(data, u32::from(self.position)) };
        info.is_none() || (info.is_int() && info.as_int() as u32 & ACCESSOR == 0)
    }
}

/// A [`DataProof`] that `key` (an exact string) of `target` is a data property, when its
/// metadata, if any, is a literal of a complete string key layout; `None` otherwise or
/// when `key` is an accessor.
pub fn data_proof(rt: &Rt, target: Gc<Dict>, key: Value) -> Option<DataProof> {
    let proof = match dict::metadata(target) {
        None => DataProof { shape: 0, position: DataProof::ABSENT },
        Some(data) => {
            let shape = data.shape.get();
            if shape == 0 || !key.is_str() {
                return None;
            }
            let position = match dict::find_fast(rt, data, key)? {
                None => DataProof::ABSENT,
                Some(index) => u8::try_from(index).ok().filter(|&index| index != DataProof::ABSENT)?,
            };
            DataProof { shape, position }
        }
    };
    proof.holds(target).then_some(proof)
}

/// [`raw_readable`], and every property writable: no property of `target` intercepts a
/// store of its name into an object inheriting from it.
pub fn plain_writable(rt: &Rt, target: Gc<Dict>) -> bool {
    metadata_entries_all(rt, target, |flags| flags & ACCESSOR == 0 && flags & WRITABLE != 0)
}

/// Metadata with more entries is treated as having an accessor: the check runs on fast paths.
const SCANNED_ENTRIES: usize = 16;

fn metadata_entries_all(rt: &Rt, target: Gc<Dict>, accept: impl Fn(u32) -> bool) -> bool {
    let Some(data) = dict::metadata(target) else { return true };
    if dict::len(data) > SCANNED_ENTRIES || dict::lookup_fast(rt, data, PROTOTYPE).flatten().is_some() {
        return false;
    }
    let mut cursor = 0;
    while let Some((key, info)) = dict::next_item(data, &mut cursor) {
        if key == hidden() || key == NOT_EXTENSIBLE || key == stash_key() {
            continue;
        }
        let accepted = if info.is_int() {
            accept(info.as_int() as u32)
        } else {
            // A deleted function key's marker; anything else is an accessor.
            info.is_none()
        };
        if !accepted {
            return false;
        }
    }
    true
}

/// Whether `target`'s descriptor table describes only data properties and leaves the
/// undescribed entries enumerable. Each described non-enumerable key goes to `hidden`,
/// which may refuse. Runs no callbacks and does not allocate.
pub(super) fn enumerable_data(target: Gc<Dict>, mut hidden_key: impl FnMut(Value) -> bool) -> bool {
    let Some(data) = dict::metadata(target) else { return true };
    let mut cursor = 0;
    while let Some((key, info)) = dict::next_item(data, &mut cursor) {
        if key == PROTOTYPE || key == NOT_EXTENSIBLE {
            continue;
        }
        if key == hidden() || !info.is_int() || info.as_int() as u32 & ACCESSOR != 0 {
            return false;
        }
        if info.as_int() as u32 & ENUMERABLE == 0 && !hidden_key(key) {
            return false;
        }
    }
    true
}

/// Whether `JSON.stringify` may walk `target`'s raw entries in order: no `[[Prototype]]`
/// override and no accessor, and every non-enumerable property symbol-keyed (serialization
/// skips symbol keys whatever their attributes). Memo tags set with `Object.defineProperty`
/// and frozen records qualify.
pub(super) fn json_plain(rt: &Rt, target: Gc<Dict>) -> bool {
    let Some(data) = dict::metadata(target) else { return true };
    super::globals::wrapper_data(rt, target.value(rt)).is_none()
        && dict::lookup_fast(rt, data, PROTOTYPE).flatten().is_none()
        && enumerable_data(target, symbols::is_symbol_value)
}

/// The attributes of a plain entry of `target`.
fn plain_flags(rt: &Rt, target: Gc<Dict>) -> u32 {
    match dict::metadata(target) {
        Some(data) if dict::lookup_fast(rt, data, hidden()).flatten().is_some() => HIDDEN_FLAGS,
        _ => DEFAULT,
    }
}

/// `[[GetOwnProperty]]` of `target`'s `key`. A lazy data property ([`define_lazy`]) is
/// computed first and stays an ordinary data property from then on.
pub(super) fn own(rt: &mut Rt, target: Gc<Dict>, key: Value) -> PyResult<Option<Property>> {
    match described(rt, target, key)? {
        Some(property) if property.flags & LAZY != 0 => resolve_lazy(rt, target, key, property),
        found => Ok(found),
    }
}

/// [`own`] for a caller that reads only the attributes (presence, enumerability,
/// configurability): a lazy data property is reported as the data property it stands for
/// without computing it, so its value here is a placeholder that must not be read.
pub(super) fn own_attributes(rt: &mut Rt, target: Gc<Dict>, key: Value) -> PyResult<Option<Property>> {
    Ok(described(rt, target, key)?.map(|property| {
        if property.flags & LAZY == 0 {
            property
        } else {
            Property::from_parts(property.flags & DEFAULT, Value::UNDEFINED, Value::UNDEFINED, Value::UNDEFINED)
        }
    }))
}

/// Defines `key` of the JS object `target` as a data property with the attributes in `flags`
/// ([`WRITABLE`], [`ENUMERABLE`], [`CONFIGURABLE`]) whose value `compute()` makes when the
/// property is first read, reflected or stored to: a builtin object's member that is costly
/// to make and seldom used (a `Bun` member whose module would load with it). It takes the
/// key's place in the key order now; until then reflection that needs only the attributes
/// (`in`, `Object.keys`, `for`-`in`, `delete`) leaves it pending. `compute` runs with
/// `this` undefined and must return the same value however often it is called.
pub(super) fn define_lazy(rt: &mut Rt, target: Gc<Dict>, key: Value, compute: Value, flags: u32) -> PyResult<()> {
    rooted(rt, 3, |rt, roots| {
        roots.set(0, target.value(rt));
        roots.set(1, key);
        roots.set(2, compute);
        store_js(rt, target, roots[1], Value::UNDEFINED)?;
        let lazy = Property::from_parts(LAZY | ACCESSOR | (flags & DEFAULT), Value::UNDEFINED, roots[2], Value::UNDEFINED);
        save(rt, target, roots[1], lazy)
    })
}

/// Computes the pending lazy data property `key` of `target` described by `pending` and
/// stores it with its attributes in place, so the key keeps its position. The computation
/// may itself have settled or removed the property: the entry is then taken as it is.
#[cold]
fn resolve_lazy(rt: &mut Rt, target: Gc<Dict>, key: Value, pending: Property) -> PyResult<Option<Property>> {
    rooted(rt, 4, |rt, roots| {
        roots.set(0, target.value(rt));
        roots.set(1, key);
        roots.set(2, pending.getter);
        let value = call_this(rt, roots[2], Value::UNDEFINED, &[])?;
        roots.set(3, value);
        match described(rt, target, roots[1])? {
            Some(current) if current.flags & LAZY != 0 && current.getter == roots[2] => {
                let flags = current.flags & DEFAULT;
                store_js(rt, target, roots[1], roots[3])?;
                save_data_flags(rt, target, roots[1], flags)?;
                Ok(Some(Property::from_parts(flags, roots[3], Value::UNDEFINED, Value::UNDEFINED)))
            }
            Some(current) if current.flags & LAZY != 0 => resolve_lazy(rt, target, roots[1], current),
            settled => Ok(settled),
        }
    })
}

/// The own property `key` of `target` as its entry and descriptor table record it; a lazy
/// data property comes back as its pending descriptor (flag [`LAZY`]).
fn described(rt: &mut Rt, target: Gc<Dict>, key: Value) -> PyResult<Option<Property>> {
    if let Some(slot) = super::control::iterator_slot(rt, target, key) {
        return Ok(super::control::slot_property(rt, slot));
    }
    let Some(value) = dict::lookup(rt, target, key)? else {
        return Ok(None);
    };
    let mut property = Property::data(value, true, true, true);
    property.flags = plain_flags(rt, target);
    if let Some(data) = dict::metadata(target)
        && let Some(info) = dict::lookup(rt, data, key)?
    {
        if info.is_int() {
            property.flags = info.as_int() as u32;
            if slot_accessor(info) {
                (property.getter, property.setter) = slot_word(rt, target, key).map_or((value, Value::UNDEFINED), slot_halves);
                property.value = Value::UNDEFINED;
            }
        } else if let Some(fields) = Gc::<Tuple>::exact(info) {
            property.flags = tuple::item(fields, 0).as_int() as u32;
            property.getter = tuple::item(fields, 1);
            property.setter = tuple::item(fields, 2);
        }
    }
    Ok(Some(property))
}

pub(super) fn has_own(rt: &mut Rt, target: Gc<Dict>, key: Value) -> PyResult<bool> {
    Ok(dict::lookup(rt, target, key)?.is_some())
}

/// Reflects ordinary dictionary properties and the own fields of native JS objects.
pub(super) fn reflect_own(rt: &mut Rt, object: Value, key: Value) -> PyResult<Option<Property>> {
    if super::proxy::is_proxy(rt, object) {
        return super::proxy::own_property(rt, object, key);
    }
    if let Some(storage) = Gc::<Dict>::downcast(object) {
        return own(rt, storage, key);
    }
    match super::native_props::own(rt, object, key)? {
        super::native_props::Own::Present(property) => return Ok(Some(property)),
        super::native_props::Own::Absent => return Ok(None),
        super::native_props::Own::NotNative => {}
    }
    if let Some(found) = super::class_prototype::own_property(rt, object, key)? {
        return Ok(found);
    }
    if let Some(function) = super::function_props::js_function(object) {
        return super::function_props::own(rt, function, key);
    }
    if let Some(items) = super::js_array(rt, object) {
        return super::array_props::reflect_own(rt, items, key);
    }
    let text = Gc::<Str>::exact(key);
    let length = text.is_some_and(|text| super::str_is(text, "length"));
    if let Some(source) = Gc::<Str>::exact(object) {
        if length {
            let n = int_value(i64::try_from(string::utf16_len(source)).unwrap_or(i64::MAX));
            return Ok(Some(Property::data(n, false, false, false)));
        }
        if let Some(index) = text.and_then(property_index)
            && let Some(value) = string::utf16_char_at(rt, source, index as usize)?
        {
            return Ok(Some(Property::data(value, false, true, false)));
        }
    }
    if let Some(found) = super::typed_array::own_property(rt, object, key)? {
        return Ok(found);
    }
    let storage = Gc::<Type>::downcast(object)
        .map(super::type_namespace)
        .or_else(|| objects::attrs::existing_dict(rt, object));
    if let Some(storage) = storage {
        if let Some(property) = own(rt, storage, key)? {
            return Ok(Some(property));
        }
        // An error's stack slot shows as its own `stack`, `line`, … data properties.
        if let Some(value) = rooted(rt, 2, |rt, roots| {
            roots.set(0, object);
            roots.set(1, key);
            super::globals::virtual_stack_property(rt, object, key)
        })? {
            return Ok(Some(Property::data(value, true, false, true)));
        }
        return Ok(None);
    }
    // No dict: own string and symbol properties may still be ordinary inline values.
    Ok(objects::attrs::instance_attribute(rt, object, key)?
        .map(|value| Property::data(value, true, true, true)))
}

pub(super) fn save(rt: &mut Rt, target: Gc<Dict>, key: Value, property: Property) -> PyResult<()> {
    if let Some(slot) = super::control::iterator_slot(rt, target, key) {
        return super::control::store_slot(rt, target, slot, Some(property));
    }
    if property.flags & (ACCESSOR | LAZY) == ACCESSOR && share_accessor(rt, target, key, property)? {
        return Ok(());
    }
    let raw = if property.accessor() { Value::UNDEFINED } else { property.value };
    store_js(rt, target, key, raw)?;
    if property.flags == plain_flags(rt, target) {
        return forget(rt, target, key);
    }
    if !property.accessor() {
        return save_data_flags(rt, target, key, property.flags);
    }
    dict::invalidate_keys_version(rt, target);
    dict::mark_accessor(rt, target);
    record_accessor(rt, target, key, property)
}

/// Defines the accessor `property` of `key` on a compact object without giving it a table
/// of its own (`dict::define_accessor`): its layout's accessor form describes the key by its
/// attributes and the key's value word takes the halves ([`slot_halves`]). `false`,
/// changing nothing, when `target` is no such object or `key` no string.
fn share_accessor(rt: &mut Rt, target: Gc<Dict>, key: Value, property: Property) -> PyResult<bool> {
    if !key.is_str() || !dict::takes_defined_accessor(rt, target) {
        return Ok(false);
    }
    let info = int_value(i64::from(property.flags));
    rooted(rt, 3, |rt, roots| {
        roots.set(0, key);
        roots.set(1, property.getter);
        roots.set(2, property.setter);
        if !property.setter.is_undefined() {
            let pair = tuple::from_slice(rt, &[property.getter, property.setter])?;
            roots.set(1, pair);
        }
        dict::define_accessor(rt, target, roots[0], info, roots[1])
    })
}

fn save_data_flags(rt: &mut Rt, target: Gc<Dict>, key: Value, flags: u32) -> PyResult<()> {
    let info = int_value(i64::from(flags));
    if key.is_obj() && symbols::is_symbol_value(key)
        && let Some(data) = dict::symbol_data_metadata(rt, target)?
    {
        return metadata_set(rt, target, data, key, info);
    }
    dict::invalidate_keys_metadata(rt, target);
    describe(rt, target, key, info)
}

/// Records the descriptor `info` of `key` in `target`'s descriptor table, created on first
/// need. A first string key starts the table as a shared one-key literal, so receivers
/// given the same attributes share its layout, which read caches prove properties by
/// ([`DataProof`], [`GetterProof`]).
fn describe(rt: &mut Rt, target: Gc<Dict>, key: Value, info: Value) -> PyResult<()> {
    if dict::metadata(target).is_some() || !key.is_str() {
        let data = metadata(rt, target)?;
        return metadata_set(rt, target, data, key, info);
    }
    rooted(rt, 2, |rt, roots| {
        roots.set(0, key);
        roots.set(1, info);
        let Some(template) = described_template(rt, key)? else {
            let data = metadata(rt, target)?;
            return metadata_set(rt, target, data, roots[0], roots[1]);
        };
        let data = dict::from_literal_template(rt, template, &[roots[1]])?;
        let data = Gc::<Dict>::exact(data).expect("fresh dict");
        // An allocation observer may have described the receiver meanwhile.
        if dict::metadata(target).is_some() {
            let data = metadata(rt, target)?;
            return metadata_set(rt, target, data, roots[0], roots[1]);
        }
        dict::set_metadata(rt, target, data)?;
        target.shape.forget_plain_table();
        Ok(())
    })
}

/// The string key [`describe`] last started a descriptor table for, by identity.
static DESCRIBED_KEY: StateKey = StateKey::new("js.describe.key");
/// The one-key literal template of [`DESCRIBED_KEY`].
static DESCRIBED_TEMPLATE: StateKey = StateKey::new("js.describe.template");

/// `dict::shared_js_template` of the one string `key`, remembered for the next object a
/// site describes the same key of: the template depends on the key alone.
fn described_template(rt: &mut Rt, key: Value) -> PyResult<Option<Gc<dict::FrozenDict>>> {
    if state_rt(rt, &DESCRIBED_KEY) == key
        && !rt.heap().alloc_observed()
        && let Some(template) = Gc::<dict::FrozenDict>::downcast(state_rt(rt, &DESCRIBED_TEMPLATE))
    {
        return Ok(Some(template));
    }
    let template = dict::shared_js_template(rt, [key].into_iter())?;
    if let Some(template) = template {
        let owner = template.value(rt);
        let vm = super::vm_of(rt);
        vm.set_state(&DESCRIBED_KEY, key);
        vm.set_state(&DESCRIBED_TEMPLATE, owner);
    }
    Ok(template)
}

/// Defines the accessor `key` of a builtin prototype that is never a namespace
/// (`Object.prototype.__proto__`). Unlike [`save`], it leaves `target`'s keys version
/// cacheable: global loads read a namespace's entries raw, but every cache over a prototype
/// declines an accessor key on its own ([`is_accessor`], [`descriptor_table`]), so one
/// intrinsic accessor does not slow every property miss that reaches the prototype.
pub(super) fn save_intrinsic_accessor(rt: &mut Rt, target: Gc<Dict>, key: Value, property: Property) -> PyResult<()> {
    debug_assert!(property.accessor());
    store_js(rt, target, key, Value::UNDEFINED)?;
    dict::invalidate_keys_version(rt, target);
    record_accessor(rt, target, key, property)
}

/// [`install_accessor`] of an intrinsic accessor on a builtin prototype that is never a
/// namespace ([`save_intrinsic_accessor`]): its keys version stays cacheable.
pub(super) fn install_intrinsic_accessor(
    rt: &mut Rt,
    target: Gc<Dict>,
    key: Value,
    getter: Value,
    setter: Value,
    attrs: Attributes,
) -> PyResult<()> {
    let property = Property { flags: (attrs.bits() & !WRITABLE) | ACCESSOR, value: Value::UNDEFINED, getter, setter };
    save_intrinsic_accessor(rt, target, key, property)
}

/// Records the accessor `property` of `key` in `target`'s descriptor table.
fn record_accessor(rt: &mut Rt, target: Gc<Dict>, key: Value, property: Property) -> PyResult<()> {
    rooted(rt, 3, |rt, roots| {
        roots.set(0, property.getter);
        roots.set(1, property.setter);
        roots.set(2, key);
        let flags = int_value(i64::from(property.flags));
        let descriptor = tuple::from_slice(rt, &[flags, property.getter, property.setter])?;
        describe(rt, target, roots[2], descriptor)
    })
}

/// The descriptor metadata of `target`, created on first need.
pub(super) fn metadata_of(rt: &mut Rt, target: Gc<Dict>) -> PyResult<Gc<Dict>> {
    metadata(rt, target)
}

/// [`save`] that records the attributes even when they are the ordinary defaults.
pub(super) fn save_explicit(rt: &mut Rt, target: Gc<Dict>, key: Value, property: Property) -> PyResult<()> {
    if property.flags != plain_flags(rt, target) || super::control::iterator_slot(rt, target, key).is_some() {
        return save(rt, target, key, property);
    }
    store_js(rt, target, key, property.value)?;
    save_data_flags(rt, target, key, property.flags)
}

/// Records `proto` as the `[[Prototype]]` of `target`, whose kind has another default
/// than `Object.prototype` (a function's `__dict__`).
pub(super) fn override_prototype(rt: &mut Rt, target: Gc<Dict>, proto: Value) -> PyResult<()> {
    dict::invalidate_keys_version(rt, target);
    let data = metadata(rt, target)?;
    metadata_set(rt, target, data, PROTOTYPE, proto)
}

/// A property descriptor whose absent fields are `None` (ES `Property Descriptor`).
#[derive(Clone, Copy, Default)]
pub(super) struct Descriptor {
    value: Option<Value>,
    getter: Option<Value>,
    setter: Option<Value>,
    enumerable: Option<bool>,
    configurable: Option<bool>,
    writable: Option<bool>,
}

impl Descriptor {
    /// `ToPropertyDescriptor`; `roots` (three slots) keep the field values alive (a getter
    /// may create them) until the caller stores the result.
    pub(super) fn parse(rt: &mut Rt, descriptor: Value, roots: &mut RootSlots<'_>) -> PyResult<Self> {
        if !is_js_object(descriptor) {
            return Err(type_error(rt, "Property description must be an object"));
        }
        let [enumerable, configurable, value, writable, getter, setter] =
            if let Some(fields) = layout_descriptor_fields(rt, descriptor) {
                fields
            } else if let Some(fields) = plain_descriptor_fields(rt, descriptor)? {
                fields
            } else {
                let names = descriptor_names(rt)?;
                let mut fields = [None; 6];
                // The spec's order: each read may run a getter or proxy trap seeing the last.
                for (index, key) in names.into_iter().enumerate() {
                    if has_property(rt, descriptor, key)? {
                        let field = get_prop(rt, descriptor, key)?;
                        // Kept across the next reads: the values rooted, the flags as bools.
                        fields[index] = Some(match [None, None, Some(0), None, Some(1), Some(2)][index] {
                            Some(slot) => {
                                roots.set(slot, field);
                                field
                            }
                            None => Value::from_bool(js_truthy(field)),
                        });
                    }
                }
                fields
            };
        roots.set(0, value.unwrap_or(Value::NONE));
        roots.set(1, getter.unwrap_or(Value::NONE));
        roots.set(2, setter.unwrap_or(Value::NONE));
        let (enumerable, configurable, writable) =
            (enumerable.map(js_truthy), configurable.map(js_truthy), writable.map(js_truthy));
        let descriptor = Self { value, getter, setter, enumerable, configurable, writable };
        if descriptor.accessor() && descriptor.is_data() {
            return Err(type_error(rt, "Invalid mixed data and accessor descriptor"));
        }
        for callable in [descriptor.getter, descriptor.setter].into_iter().flatten() {
            if !callable.is_undefined() && !is_callable(rt, callable) {
                return Err(type_error(rt, "Accessor must be a function or undefined"));
            }
        }
        Ok(descriptor)
    }

}

/// `ToPropertyDescriptor`'s field names in the order it reads them: `enumerable`,
/// `configurable`, `value`, `writable`, `get`, `set`.
fn descriptor_names(rt: &mut Rt) -> PyResult<[Value; 6]> {
    let mut names = state_rt(rt, &DESCRIPTOR_NAMES);
    if names.is_unbound() {
        let mut interned = [Value::NONE; 6];
        for (slot, field) in interned.iter_mut().zip(["enumerable", "configurable", "value", "writable", "get", "set"]) {
            *slot = name(rt, field)?;
        }
        names = tuple::from_slice(rt, &interned)?;
        super::vm_of(rt).set_state(&DESCRIPTOR_NAMES, names);
    }
    let names = Gc::<Tuple>::exact(names).expect("descriptor field names");
    Ok(core::array::from_fn(|index| tuple::item(names, index)))
}

static DESCRIPTOR_NAMES: StateKey = StateKey::new("js.ToPropertyDescriptor.names");

/// The fields of a descriptor that is a plain object without accessors or a `[[Prototype]]`
/// override, each an own data property or absent from it and from `Object.prototype`: no
/// read can run code, so `HasProperty` and `Get` of a field are one raw probe. `None` sends
/// any other descriptor to the general reads.
fn plain_descriptor_fields(rt: &mut Rt, descriptor: Value) -> PyResult<Option<[Option<Value>; 6]>> {
    let names = descriptor_names(rt)?;
    Ok(plain_fields(rt, descriptor, &names))
}

/// [`plain_descriptor_fields`] with the field names.
fn plain_fields(rt: &mut Rt, descriptor: Value, names: &[Value; 6]) -> Option<[Option<Value>; 6]> {
    let map = Gc::<Dict>::exact(descriptor)?;
    let root = Gc::<Dict>::exact(state_rt(rt, &JS_OBJECT_PROTO_KEY))?;
    // `raw_readable` refuses accessors and a `[[Prototype]]` override, so the chain is
    // `map`, then `Object.prototype`. None of the names is a lazy global.
    if !raw_readable(rt, map) {
        return None;
    }
    let mut fields = [None; 6];
    // A descriptor literal's keys are the interned names themselves: when every entry is
    // one of them by identity, the other names are absent without a probe.
    let entries = dict::entries_end(map);
    let mut found = 0;
    if entries <= names.len() {
        let mut layout = u64::MAX << 16;
        for index in 0..entries {
            let Some((key, value)) = dict::entry_pair(map, index as u32) else { continue };
            if let Some(field) = names.iter().position(|&name| name == key) {
                if objects::runtime::is_lazy_import(value) {
                    return None;
                }
                fields[field] = Some(value);
                found += 1;
                layout &= !(NO_FIELD << (16 + 4 * field)) | (index as u64) << (16 + 4 * field);
            }
        }
        if found == dict::len(map) && descriptor_free_root(rt, root, names) {
            // Without a hole every entry is its string slot's ordinal.
            if found == entries {
                remember_descriptor_layout(rt, map, layout);
            }
            return Some(fields);
        }
    }
    for (field, &key) in fields.iter_mut().zip(names) {
        match dict::lookup_fast(rt, map, key)? {
            Some(value) => *field = Some(value),
            None if dict::lookup_fast(rt, root, key)?.is_none() => {}
            None => return None,
        }
    }
    Some(fields)
}

/// The string key layouts of the descriptor literals [`plain_descriptor_fields`] last read
/// by identity, one per low bits of the shape id, each an int: the shape id in the low 16
/// bits, then for each field of [`descriptor_names`] the 4-bit ordinal of its value word
/// ([`NO_FIELD`]: absent). Shape ids are never reused for other keys, so nothing
/// invalidates an entry; the sites of a program alternate between a few literals.
static DESCRIPTOR_LAYOUTS: [StateKey; 8] = [
    StateKey::new("js.ToPropertyDescriptor.layout0"),
    StateKey::new("js.ToPropertyDescriptor.layout1"),
    StateKey::new("js.ToPropertyDescriptor.layout2"),
    StateKey::new("js.ToPropertyDescriptor.layout3"),
    StateKey::new("js.ToPropertyDescriptor.layout4"),
    StateKey::new("js.ToPropertyDescriptor.layout5"),
    StateKey::new("js.ToPropertyDescriptor.layout6"),
    StateKey::new("js.ToPropertyDescriptor.layout7"),
];

/// The ordinal [`DESCRIPTOR_LAYOUTS`] give a field the literal lacks.
const NO_FIELD: u64 = 15;

/// Remembers the layout of `map`, a descriptor every entry of which is one of the field
/// names, when it is a compact literal without metadata: the next descriptor of that
/// literal is read by [`layout_descriptor_fields`]. `ordinals` has each field's ordinal at
/// its place in a [`DESCRIPTOR_LAYOUTS`] entry, above 16 clear bits.
#[inline]
fn remember_descriptor_layout(rt: &mut Rt, map: Gc<Dict>, ordinals: u64) {
    let shape = map.shape.strings();
    if shape == 0 || dict::metadata(map).is_some() {
        return;
    }
    let bits = (ordinals & ((1 << 40) - 1)) | u64::from(shape);
    let key = &DESCRIPTOR_LAYOUTS[usize::from(shape) & 7];
    if state_rt(rt, key) != int_value(bits.cast_signed()) {
        super::vm_of(rt).set_state(key, int_value(bits.cast_signed()));
    }
}

/// [`plain_descriptor_fields`] for a descriptor whose layout is a remembered one
/// ([`DESCRIPTOR_LAYOUTS`]): one shape compare, then each field's value word by its ordinal.
/// Such a literal has no metadata (no accessor, the default `[[Prototype]]`) and a compact
/// shape holds no lazy import; an absent field is absent from `Object.prototype` too while
/// its keys version is the proved one ([`DESCRIPTOR_FREE_ROOT`]).
#[inline]
fn layout_descriptor_fields(rt: &Rt, descriptor: Value) -> Option<[Option<Value>; 6]> {
    let map = Gc::<Dict>::exact(descriptor)?;
    let shape = map.shape.strings();
    let layout = state_rt(rt, &DESCRIPTOR_LAYOUTS[usize::from(shape) & 7]);
    if shape == 0 || !layout.is_int() {
        return None;
    }
    let bits = layout.as_int().cast_unsigned();
    if bits & 0xffff != u64::from(shape) || dict::metadata(map).is_some() {
        return None;
    }
    let root = Gc::<Dict>::exact(state_rt(rt, &JS_OBJECT_PROTO_KEY))?;
    let proved = state_rt(rt, &DESCRIPTOR_FREE_ROOT);
    if !proved.is_int() || proved.as_int() != i64::from(root.keys_version.get()) {
        return None;
    }
    Some(core::array::from_fn(|field| {
        let ordinal = (bits >> (16 + 4 * field)) & NO_FIELD;
        // SAFETY: the shape fixes the ordinal of each live own string slot.
        (ordinal != NO_FIELD).then(|| unsafe { dict::inline_value_at(map, ordinal as u32) })
    }))
}

/// The keys version of `Object.prototype` at which none of the descriptor field names was
/// a key of it: while it stands, a descriptor's missing field is missing from its chain.
static DESCRIPTOR_FREE_ROOT: StateKey = StateKey::new("js.ToPropertyDescriptor.root");

/// Whether `Object.prototype` (`root`) has none of the descriptor field names, proved once
/// per keys version of it.
fn descriptor_free_root(rt: &mut Rt, root: Gc<Dict>, names: &[Value; 6]) -> bool {
    let version = dict::keys_version(rt, root);
    if version == 0 {
        return false;
    }
    let proved = state_rt(rt, &DESCRIPTOR_FREE_ROOT);
    if proved.is_int() && proved.as_int() == i64::from(version) {
        return true;
    }
    if !names.iter().all(|&key| dict::lookup_fast(rt, root, key) == Some(None)) {
        return false;
    }
    super::vm_of(rt).set_state(&DESCRIPTOR_FREE_ROOT, int_value(i64::from(version)));
    true
}

impl Descriptor {
    /// `{ value }`: changes only the value (`OrdinarySetWithOwnDescriptor` on an existing
    /// receiver property).
    pub(super) const fn value_only(value: Value) -> Self {
        Self { value: Some(value), getter: None, setter: None, enumerable: None, configurable: None, writable: None }
    }

    /// The descriptor of `CreateDataProperty`: a writable, enumerable, configurable value.
    pub(super) const fn plain(value: Value) -> Self {
        Self {
            value: Some(value),
            getter: None,
            setter: None,
            enumerable: Some(true),
            configurable: Some(true),
            writable: Some(true),
        }
    }

    /// A writable, configurable value that is not enumerable (the state builtins keep on
    /// their instances, as an `Error`'s `line` and `column`).
    pub(super) const fn hidden(value: Value) -> Self {
        Self {
            value: Some(value),
            getter: None,
            setter: None,
            enumerable: Some(false),
            configurable: Some(true),
            writable: Some(true),
        }
    }

    /// A complete data descriptor (every field present).
    pub(super) const fn full_data(value: Value, writable: bool, enumerable: bool, configurable: bool) -> Self {
        Self {
            value: Some(value),
            getter: None,
            setter: None,
            enumerable: Some(enumerable),
            configurable: Some(configurable),
            writable: Some(writable),
        }
    }

    /// A complete accessor descriptor; an absent half is `undefined`.
    pub(super) const fn full_accessor(getter: Value, setter: Value, enumerable: bool, configurable: bool) -> Self {
        Self {
            value: None,
            getter: Some(getter),
            setter: Some(setter),
            enumerable: Some(enumerable),
            configurable: Some(configurable),
            writable: None,
        }
    }

    /// The descriptor `SetIntegrityLevel` applies to one key: non-configurable, and for a
    /// frozen data property also non-writable.
    pub(super) const fn locked(writable: Option<bool>) -> Self {
        Self { value: None, getter: None, setter: None, enumerable: None, configurable: Some(false), writable }
    }

    /// The `configurable` field, if present.
    pub(super) const fn configurable(&self) -> Option<bool> {
        self.configurable
    }

    /// The `writable` field, if present.
    pub(super) const fn writable(&self) -> Option<bool> {
        self.writable
    }

    pub(super) const fn accessor(&self) -> bool {
        self.getter.is_some() || self.setter.is_some()
    }

    const fn is_data(&self) -> bool {
        self.value.is_some() || self.writable.is_some()
    }

    /// The fields as a typed array's `[[DefineOwnProperty]]` takes them.
    pub(super) const fn request(&self) -> super::typed_array::DefineRequest {
        super::typed_array::DefineRequest {
            value: self.value,
            getter: self.getter,
            setter: self.setter,
            writable: self.writable,
            enumerable: self.enumerable,
            configurable: self.configurable,
        }
    }

    /// `FromPropertyDescriptor`: a fresh object with the present fields only.
    pub(super) fn to_object(&self, rt: &mut Rt) -> PyResult<Value> {
        let result = dict::new(rt)?;
        rooted(rt, 1, |rt, roots| {
            roots.set(0, result);
            let target = Gc::<Dict>::exact(result).expect("fresh dict");
            if let Some(value) = self.value {
                put(rt, target, "value", value)?;
            }
            if let Some(writable) = self.writable {
                put(rt, target, "writable", Value::from_bool(writable))?;
            }
            if let Some(getter) = self.getter {
                put(rt, target, "get", getter)?;
            }
            if let Some(setter) = self.setter {
                put(rt, target, "set", setter)?;
            }
            if let Some(enumerable) = self.enumerable {
                put(rt, target, "enumerable", Value::from_bool(enumerable))?;
            }
            if let Some(configurable) = self.configurable {
                put(rt, target, "configurable", Value::from_bool(configurable))?;
            }
            Ok(result)
        })
    }

    /// `CompletePropertyDescriptor` as a descriptor with every field of its kind present.
    pub(super) fn completed(&self) -> Self {
        let property = self.complete();
        let accessor = property.accessor();
        Self {
            value: (!accessor).then_some(property.value),
            getter: accessor.then_some(property.getter),
            setter: accessor.then_some(property.setter),
            enumerable: Some(property.enumerable()),
            configurable: Some(property.configurable()),
            writable: (!accessor).then_some(property.writable()),
        }
    }

    /// `CompletePropertyDescriptor`: absent fields take their defaults.
    pub(super) fn complete(&self) -> Property {
        let mut property = Property::data(Value::UNDEFINED, false, false, false);
        if self.accessor() {
            property.flags = ACCESSOR;
            property.getter = self.getter.unwrap_or(Value::UNDEFINED);
            property.setter = self.setter.unwrap_or(Value::UNDEFINED);
        } else {
            property.value = self.value.unwrap_or(Value::UNDEFINED);
            if self.writable == Some(true) {
                property.flags |= WRITABLE;
            }
        }
        if self.enumerable == Some(true) {
            property.flags |= ENUMERABLE;
        }
        if self.configurable == Some(true) {
            property.flags |= CONFIGURABLE;
        }
        property
    }

    /// `IsCompatiblePropertyDescriptor`: whether `ValidateAndApplyPropertyDescriptor` would
    /// accept this descriptor for the property `current` (absent: a new property of an
    /// object that is `extensible` or not).
    pub(super) fn compatible(&self, current: Option<Property>, extensible: bool) -> bool {
        let Some(property) = current else {
            return extensible;
        };
        if property.configurable() {
            return true;
        }
        let change_kind =
            (self.accessor() && !property.accessor()) || (self.is_data() && property.accessor());
        if self.configurable == Some(true)
            || self.enumerable.is_some_and(|enumerable| enumerable != property.enumerable())
            || change_kind
        {
            return false;
        }
        if property.accessor() {
            return !(self.getter.is_some_and(|getter| !same_value(getter, property.getter))
                || self.setter.is_some_and(|setter| !same_value(setter, property.setter)));
        }
        property.writable()
            || !(self.writable == Some(true)
                || self.value.is_some_and(|value| !same_value(value, property.value)))
    }

    /// The property after applying this descriptor to `current` (absent: a new property),
    /// once [`Self::compatible`] accepted it.
    pub(super) fn apply(&self, current: Option<Property>) -> Property {
        let Some(mut property) = current else {
            return self.complete();
        };
        let change_kind =
            (self.accessor() && !property.accessor()) || (self.is_data() && property.accessor());
        if change_kind {
            property = Property {
                flags: (property.flags & (ENUMERABLE | CONFIGURABLE))
                    | if self.accessor() { ACCESSOR } else { 0 },
                ..Property::data(Value::UNDEFINED, false, false, false)
            };
        }
        for (flag, requested) in [
            (ENUMERABLE, self.enumerable),
            (CONFIGURABLE, self.configurable),
            (WRITABLE, self.writable),
        ] {
            if let Some(enabled) = requested {
                property.flags = if enabled {
                    property.flags | flag
                } else {
                    property.flags & !flag
                };
            }
        }
        if let Some(value) = self.value {
            property.value = value;
        }
        if let Some(getter) = self.getter {
            property.getter = getter;
        }
        if let Some(setter) = self.setter {
            property.setter = setter;
        }
        property
    }
}

/// `SameValue`.
#[inline]
pub fn same_value(a: Value, b: Value) -> bool {
    match (
        super::ops_helpers::number_of(a),
        super::ops_helpers::number_of(b),
    ) {
        (Some(a), Some(b)) if a == 0.0 && b == 0.0 => a.is_sign_negative() == b.is_sign_negative(),
        (Some(a), Some(b)) if a.is_nan() && b.is_nan() => true,
        _ => js_strict_eq(a, b),
    }
}

/// Creates an ordinary enumerable data property, as object spread does, without invoking setters.
pub(super) fn define_data(rt: &mut Rt, target: Gc<Dict>, key: Value, value: Value) -> PyResult<()> {
    if dict::metadata(target).is_none() {
        return store_js(rt, target, key, value);
    }
    let outcome = define_checked(rt, target, key, &Descriptor::plain(value))?;
    strict(rt, outcome)
}

/// Installs a data descriptor for a builtin without running guest code.
pub(super) fn install_data(
    rt: &mut Rt,
    target: Gc<Dict>,
    key: Value,
    value: Value,
    attrs: Attributes,
) -> PyResult<()> {
    save(
        rt,
        target,
        key,
        Property {
            flags: attrs.bits(),
            value,
            getter: Value::UNDEFINED,
            setter: Value::UNDEFINED,
        },
    )
}

/// Installs an accessor descriptor for a builtin without running guest code.
pub(super) fn install_accessor(
    rt: &mut Rt,
    target: Gc<Dict>,
    key: Value,
    getter: Value,
    setter: Value,
    attrs: Attributes,
) -> PyResult<()> {
    save(
        rt,
        target,
        key,
        Property {
            flags: (attrs.bits() & !WRITABLE) | ACCESSOR,
            value: Value::UNDEFINED,
            getter,
            setter,
        },
    )
}

/// The storage and parsed descriptor of a `[[DefineOwnProperty]]` of `key` on `object`
/// with `descriptor` that runs no guest code and has nothing to validate against but
/// extensibility: `object` is an exact dict or `JsProtoDict` other than the global object
/// that nothing watches, `key` a string it lacks (so no lazy value to compute and no
/// current property), and `descriptor` a descriptor literal of a remembered layout
/// ([`layout_descriptor_fields`]), whose fields are read without a lookup, that is valid
/// (the general parse reports a mixed descriptor or an accessor that is no function).
fn quiet_define(rt: &Rt, object: Value, key: Value, descriptor: Value) -> Option<(Gc<Dict>, Descriptor)> {
    let target = super::exact_js_dict(rt, object)?;
    if !key.is_str() || object == state_rt(rt, &super::JS_BUILTINS_KEY) || dict::watchers(target) != 0 {
        return None;
    }
    let [enumerable, configurable, value, writable, getter, setter] = layout_descriptor_fields(rt, descriptor)?;
    let (enumerable, configurable, writable) =
        (enumerable.map(js_truthy), configurable.map(js_truthy), writable.map(js_truthy));
    let requested = Descriptor { value, getter, setter, enumerable, configurable, writable };
    if requested.accessor()
        && (requested.is_data()
            || [getter, setter].into_iter().flatten().any(|half| !half.is_undefined() && !is_callable(rt, half)))
    {
        return None;
    }
    (dict::lookup_fast(rt, target, key) == Some(None)).then_some((target, requested))
}

/// Whether [`define_quietly`] takes the define: compiled code's probe for calling it
/// without publishing a frame.
pub(super) fn defines_quietly(rt: &Rt, object: Value, key: Value, descriptor: Value) -> bool {
    quiet_define(rt, object, key, descriptor).is_some()
}

/// `Object.defineProperty(object, key, descriptor)` in its common form ([`quiet_define`]),
/// without the proxy, exotic-receiver and current-property steps the general define takes
/// before reaching the same [`save`]. `None`, changing nothing, for any other form.
///
/// # Errors
/// `TypeError` for a non-extensible `object`; allocation errors.
pub(super) fn define_quietly(rt: &mut Rt, object: Value, key: Value, descriptor: Value) -> Option<PyResult<()>> {
    let (target, requested) = quiet_define(rt, object, key, descriptor)?;
    if !extensible(rt, target) {
        return Some(Err(type_error(rt, "Cannot define property")));
    }
    let property = requested.complete();
    Some(rooted(rt, 5, |rt, roots| {
        roots.set(0, object);
        roots.set(1, key);
        roots.set(2, property.value);
        roots.set(3, property.getter);
        roots.set(4, property.setter);
        save(rt, target, roots[1], property)
    }))
}

/// `ValidateAndApplyPropertyDescriptor` on a dict, reporting a refusal.
pub(super) fn define_checked(
    rt: &mut Rt,
    target: Gc<Dict>,
    key: Value,
    requested: &Descriptor,
) -> PyResult<Outcome> {
    let current = own(rt, target, key)?;
    if current.is_none() && !extensible(rt, target) {
        return Ok(Err("Cannot define property on a non-extensible object"));
    }
    if !requested.compatible(current, true) {
        return Ok(Err("Cannot redefine non-configurable property"));
    }
    save(rt, target, key, requested.apply(current))?;
    Ok(Ok(()))
}

/// Ordinary `[[DefineOwnProperty]]` of any JS value that is not a proxy: typed-array
/// elements, then dicts; other objects take a data value through an assignment and refuse
/// accessors.
pub(super) fn define_own(rt: &mut Rt, object: Value, key: Value, requested: &Descriptor) -> PyResult<Outcome> {
    // A plain object is none of the receivers the hooks below answer for (a boxed string,
    // an error, a buffer family member).
    if let Some(storage) = super::exact_js_dict(rt, object) {
        return define_checked(rt, storage, key, requested);
    }
    if let Some(property) = super::native_props::boxed_property(rt, object, key)? {
        return Ok(if requested.compatible(Some(property), false) { Ok(()) } else { Err("Cannot redefine property") });
    }
    if super::globals::is_error(rt, object) && super::globals::is_stack_key(key) {
        super::globals::materialize_stack(rt, object)?;
    }
    if let Some(accepted) = super::typed_array::define_own_property(rt, object, key, requested.request())? {
        return Ok(if accepted { Ok(()) } else { Err("Cannot redefine property") });
    }
    if let Some(outcome) = super::typed_array::define_named(rt, object, key, requested)? {
        return Ok(outcome);
    }
    if let Some(storage) = Gc::<Dict>::downcast(object) {
        return define_checked(rt, storage, key, requested);
    }
    if let Some(items) = super::js_array(rt, object) {
        return super::array_props::define_own(rt, items, key, requested);
    }
    if let Some(outcome) = super::class_prototype::define_own(rt, object, key, requested)? {
        return Ok(outcome);
    }
    if let Some(function) = super::function_props::js_function(object) {
        return super::function_props::define_own(rt, function, key, requested);
    }
    if let Some(storage) = super::native_props::materialize(rt, object)? {
        return define_checked(rt, storage, key, requested);
    }
    if requested.accessor() {
        return Ok(Err("accessor properties are not supported"));
    }
    if let Some(value) = requested.value {
        super::ops_helpers::set_prop(rt, object, key, value)?;
    }
    Ok(Ok(()))
}

/// Defines (or merges into) one accessor half, as an object literal `get`/`set` does:
/// enumerable and configurable, keeping the other half of an existing accessor.
pub(super) fn define_accessor_half(
    rt: &mut Rt,
    target: Gc<Dict>,
    key: Value,
    function: Value,
    setter: bool,
) -> PyResult<()> {
    let descriptor = Descriptor {
        getter: (!setter).then_some(function),
        setter: setter.then_some(function),
        enumerable: Some(true),
        configurable: Some(true),
        ..Descriptor::default()
    };
    let current = own(rt, target, key)?;
    if !descriptor.compatible(current, true) {
        return Err(type_error(rt, "Cannot redefine non-configurable property"));
    }
    save(rt, target, key, descriptor.apply(current))
}

/// Makes the entries `slots` of a fresh object literal accessor properties, enumerable and
/// configurable: the value word of each already holds its halves ([`slot_halves`]).
///
/// The literal keeps its inline storage: its template's accessor form supplies the one
/// descriptor table all such literals read (`dict::share_accessors`), and the first write
/// to a descriptor gives the object its own. A literal that cannot share (no inline
/// storage, an exhausted table) gets each accessor as [`save`] records it.
pub(super) fn define_accessors(rt: &mut Rt, target: Gc<Dict>, slots: &[usize]) -> PyResult<()> {
    let info = int_value(i64::from(ACCESSOR | ENUMERABLE | CONFIGURABLE));
    if target.value(rt).is_dict() && dict::share_accessors(rt, target, slots, info)? {
        return Ok(());
    }
    rooted(rt, 3, |rt, roots| {
        for &slot in slots {
            let mut cursor = slot;
            let Some((key, raw)) = dict::next_item(target, &mut cursor) else { continue };
            let (getter, setter) = slot_halves(raw);
            roots.set(0, key);
            roots.set(1, getter);
            roots.set(2, setter);
            save(rt, target, key, Property::accessor_pair(getter, setter, true, true))?;
        }
        Ok(())
    })
}

/// A strict JS assignment. Descriptor lookups need no calling operation until the selected
/// setter. Python dict subclasses keep their raw mapping store.
pub(super) fn set(rt: &mut Rt, target: Gc<Dict>, key: Value, value: Value) -> PyResult<()> {
    let outcome = assign(rt, target, key, value)?;
    strict(rt, outcome)
}

/// `[[Set]]` of a dict as its own receiver, reporting a refused assignment (a read-only or
/// getter-only property, a non-extensible object, a proxy trap's `false`) instead of
/// throwing. A proxy on the prototype chain receives the assignment with this receiver.
pub(super) fn assign(rt: &mut Rt, target: Gc<Dict>, key: Value, value: Value) -> PyResult<Outcome> {
    let receiver = target.value(rt);
    if !is_js_dict(rt, receiver) {
        dict::setitem(rt, target, key, value)?;
        return Ok(Ok(()));
    }
    // An exact dict without metadata is extensible, has only writable own data,
    // and inherits directly from Object.prototype (itself the end of the chain).
    // If the root has no intercepting descriptor for this name, hit and miss
    // have the same action. Let the actual store do the only receiver probe.
    if receiver.is_dict() && key.is_str() && dict::metadata(target).is_none()
        && dict::has_only_exact_str_keys(&target) && dict::watchers(target) == 0
        && let Some(proto) = Gc::<Dict>::exact(state_rt(rt, &JS_OBJECT_PROTO_KEY))
        && dict::has_only_exact_str_keys(&proto)
        && dict::metadata(proto).is_none_or(|data|
            dict::lookup_fast(rt, data, key).is_some_and(|info| info.is_none_or(writable_info)))
    {
        dict::set_js_property(rt, target, key, value)?;
        return Ok(Ok(()));
    }
    // An own entry without metadata is a plain writable data property.
    if dict::metadata(target).is_none() && dict::lookup(rt, target, key)?.is_some() {
        store_js(rt, target, key, value)?;
        return Ok(Ok(()));
    }
    let mut current = receiver;
    let mut own_entry = false;
    for _ in 0..MAX_CHAIN {
        // Class prototypes and other non-dict links are not consulted, as before descriptors.
        let Some(storage) = Gc::<Dict>::downcast(current) else {
            if super::proxy::is_proxy(rt, current) {
                let done = super::proxy::set(rt, current, key, value, receiver)?;
                return Ok(if done { Ok(()) } else { Err("'set' on proxy: trap returned falsish") });
            }
            // Native own accessors and integer-indexed exotics use the original
            // receiver, including when reached as a dictionary's prototype.
            if super::native_expando::accepts(rt, current) || super::typed_array::is_buffer_family(current) {
                let done = super::proxy::set(rt, current, key, value, receiver)?;
                return Ok(if done { Ok(()) } else { Err("Cannot assign to read-only property") });
            }
            break;
        };
        if let Some(property) = own(rt, storage, key)? {
            if property.accessor() {
                if property.setter.is_undefined() {
                    return Ok(Err("Cannot set a property which has only a getter"));
                }
                rooted(rt, 3, |rt, roots| {
                    roots.set(0, property.setter);
                    roots.set(1, receiver);
                    roots.set(2, value);
                    call_this(rt, property.setter, receiver, &[value])
                })?;
                return Ok(Ok(()));
            }
            if !property.writable() {
                return Ok(Err("Cannot assign to read-only property"));
            }
            own_entry = current == receiver;
            break;
        }
        current = prototype_or_default(rt, storage);
    }
    if !own_entry && !extensible(rt, target) {
        return Ok(Err("Cannot add property to a non-extensible object"));
    }
    if super::control::iterator_slot(rt, target, key).is_some() {
        // The slot holds the property whatever its attributes; an absent one is created
        // as an assignment creates any property.
        let property = match own(rt, target, key)?.filter(|_| own_entry) {
            Some(current) => Descriptor::value_only(value).apply(Some(current)),
            None => Property::data(value, true, true, true),
        };
        return save(rt, target, key, property).map(Ok);
    }
    if !own_entry && plain_flags(rt, target) != DEFAULT {
        save(rt, target, key, Property::data(value, true, true, true))?;
        return Ok(Ok(()));
    }
    store_js(rt, target, key, value)?;
    Ok(Ok(()))
}

/// `[[Delete]]`; the key's attributes leave with it, so a later plain store is ordinary.
pub(super) fn delete(rt: &mut Rt, target: Gc<Dict>, key: Value) -> PyResult<()> {
    let outcome = remove(rt, target, key)?;
    strict(rt, outcome)
}

/// [`delete`] reporting a non-configurable property instead of throwing.
pub(super) fn remove(rt: &mut Rt, target: Gc<Dict>, key: Value) -> PyResult<Outcome> {
    let Some(property) = own_attributes(rt, target, key)? else {
        return Ok(Ok(()));
    };
    if !property.configurable() {
        return Ok(Err("Cannot delete non-configurable property"));
    }
    if let Some(slot) = super::control::iterator_slot(rt, target, key) {
        super::control::store_slot(rt, target, slot, None)?;
        return Ok(Ok(()));
    }
    dict::remove_js_property(rt, target, key)?;
    forget(rt, target, key)?;
    Ok(Ok(()))
}

/// Drops `key`'s attributes, if any, after its entry was removed or replaced by plain data.
pub(super) fn forget(rt: &mut Rt, target: Gc<Dict>, key: Value) -> PyResult<()> {
    if let Some(data) = dict::metadata(target)
        && dict::lookup(rt, data, key)?.is_some()
    {
        let data = if dict::metadata_shared(target) { own_metadata(rt, target)? } else { data };
        dict::delitem(rt, data, key)?;
    }
    Ok(())
}

pub(super) fn seal(rt: &mut Rt, target: Gc<Dict>, freeze: bool) -> PyResult<()> {
    prevent_extensions(rt, target)?;
    let locked = !(CONFIGURABLE | if freeze { WRITABLE } else { 0 });
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(target, &mut cursor) {
        let mut property = own(rt, target, key)?.expect("own key");
        property.flags &= locked;
        save(rt, target, key, property)?;
    }
    if let Some(slot) = super::control::prototype_iterator_slot(rt, target)
        && let Some(mut property) = super::control::slot_property(rt, slot)
    {
        property.flags &= locked;
        super::control::store_slot(rt, target, slot, Some(property))?;
    }
    Ok(())
}

pub(super) fn sealed(rt: &mut Rt, target: Gc<Dict>, frozen: bool) -> PyResult<bool> {
    if extensible(rt, target) {
        return Ok(false);
    }
    let locked = |property: Property| !(property.configurable() || (frozen && !property.accessor() && property.writable()));
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(target, &mut cursor) {
        let property = own(rt, target, key)?.expect("own key");
        if !locked(property) {
            return Ok(false);
        }
    }
    Ok(super::control::prototype_iterator_slot(rt, target)
        .and_then(|slot| super::control::slot_property(rt, slot))
        .is_none_or(locked))
}
