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
use objects::{Gc, PyResult, Rt, instance};

use super::ops_helpers::{MAX_CHAIN, get_prop, has_property, js_truthy, property_index};
use super::{
    JS_OBJECT_PROTO_KEY, PROTO_FIELD, call_this, int_value, is_callable, is_js_object,
    is_proto_dict, js_strict_eq, js_to_string, name, new_proto_dict_rt, proto_dict_proto, put,
    state_rt, symbols, type_error,
};

const ENUMERABLE: u32 = 1;
const CONFIGURABLE: u32 = 2;
const WRITABLE: u32 = 4;
const ACCESSOR: u32 = 8;
const DEFAULT: u32 = ENUMERABLE | CONFIGURABLE | WRITABLE;
// JS property keys are strings or symbols and cannot collide with these two entries.
const PROTOTYPE: Value = Value::FALSE;
const NOT_EXTENSIBLE: Value = Value::TRUE;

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

    pub(super) const fn enumerable(self) -> bool {
        self.flags & ENUMERABLE != 0
    }

    const fn accessor(self) -> bool {
        self.flags & ACCESSOR != 0
    }

    const fn configurable(self) -> bool {
        self.flags & CONFIGURABLE != 0
    }

    const fn writable(self) -> bool {
        self.flags & WRITABLE != 0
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
        let result = dict::new(rt)?;
        rooted(rt, 1, |rt, roots| {
            roots.set(0, result);
            let target = Gc::<Dict>::exact(result).expect("fresh dict");
            if self.accessor() {
                put(rt, target, "get", self.getter)?;
                put(rt, target, "set", self.setter)?;
            } else {
                put(rt, target, "value", self.value)?;
                put(rt, target, "writable", Value::from_bool(self.writable()))?;
            }
            put(rt, target, "enumerable", Value::from_bool(self.enumerable()))?;
            put(rt, target, "configurable", Value::from_bool(self.configurable()))?;
            Ok(result)
        })
    }
}

fn metadata(rt: &mut Rt, target: Gc<Dict>) -> PyResult<Gc<Dict>> {
    if let Some(existing) = dict::metadata(target) {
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
fn store(rt: &mut Rt, target: Gc<Dict>, key: Value, value: Value) -> PyResult<()> {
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

/// The explicit `[[Prototype]]`, including `null`: an exact dict's metadata override, else
/// a `JsProtoDict`'s field. `None` means `Object.prototype`.
pub(super) fn prototype(rt: &Rt, target: Gc<Dict>) -> Option<Value> {
    if let Some(data) = dict::metadata(target)
        && let Some(proto) = dict::lookup_fast(rt, data, PROTOTYPE).flatten()
    {
        return Some(proto);
    }
    let value = target.value(rt);
    is_proto_dict(rt, value).then(|| proto_dict_proto(rt, value))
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

/// `[[SetPrototypeOf]]`. A `JsProtoDict` keeps its representation: its field is what the
/// compiled prototype-link guard compares. Exact dicts record an override in metadata,
/// which excludes them from native shape routes.
pub(super) fn set_prototype(rt: &mut Rt, target: Gc<Dict>, value: Value) -> PyResult<()> {
    if !value.is_none() && !is_js_object(value) {
        return Err(type_error(
            rt,
            "Object prototype may only be an Object or null",
        ));
    }
    let default = state_rt(rt, &JS_OBJECT_PROTO_KEY);
    if prototype_or_default(rt, target) == value {
        return Ok(());
    }
    if target.value(rt) == default || !extensible(rt, target) {
        return Err(type_error(rt, "Object is not extensible"));
    }
    let mut next = value;
    let target_value = target.value(rt);
    for _ in 0..MAX_CHAIN {
        let Some(object) = Gc::<Dict>::downcast(next) else { break };
        if next == target_value {
            return Err(type_error(rt, "Cyclic __proto__ value"));
        }
        let Some(proto) = prototype(rt, object) else { break };
        next = proto;
    }
    if is_proto_dict(rt, target_value) {
        instance::set_field(rt, target_value, PROTO_FIELD, value);
        return Ok(());
    }
    let data = metadata(rt, target)?;
    dict::setitem(rt, data, PROTOTYPE, value)
}

pub(super) fn extensible(rt: &Rt, object: Gc<Dict>) -> bool {
    dict::metadata(object).is_none_or(|data| {
        dict::lookup_fast(rt, data, NOT_EXTENSIBLE)
            .flatten()
            .is_none()
    })
}

pub(super) fn prevent_extensions(rt: &mut Rt, object: Gc<Dict>) -> PyResult<()> {
    let data = metadata(rt, object)?;
    dict::setitem(rt, data, NOT_EXTENSIBLE, Value::TRUE)
}

pub(super) fn own(rt: &mut Rt, target: Gc<Dict>, key: Value) -> PyResult<Option<Property>> {
    let Some(value) = dict::lookup(rt, target, key)? else {
        return Ok(None);
    };
    let mut property = Property::data(value, true, true, true);
    if let Some(data) = dict::metadata(target)
        && let Some(info) = dict::lookup(rt, data, key)?
    {
        if info.is_int() {
            property.flags = info.as_int() as u32;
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
    if let Some(storage) = Gc::<Dict>::downcast(object) {
        return own(rt, storage, key);
    }
    if let Some(value) = super::resource::own_field(rt, object, key) {
        return Ok(Some(Property::data(value, true, false, true)));
    }
    let text = Gc::<Str>::exact(key);
    let length = text.is_some_and(|text| super::str_is(text, "length"));
    if let Some(values) = Gc::<List>::exact(object).or_else(|| super::arguments::items(rt, object))
    {
        if length {
            let n = int_value(i64::try_from(list::len(values)).unwrap_or(i64::MAX));
            return Ok(Some(Property::data(
                n,
                true,
                false,
                super::arguments::items(rt, object).is_some(),
            )));
        }
        if let Some(index) = text.and_then(property_index).map(|index| index as usize)
            && list::has_own_index(values, index)
        {
            let value = list::item_at(values, index).expect("own array index");
            return Ok(Some(Property::data(value, true, true, true)));
        }
    }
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
    if let Some(array) = super::buffers::typed_array(&object) {
        // Elements are writable unless a readonly export backs the view; expandos are
        // ordinary data properties.
        let element = text.and_then(property_index).is_some();
        let writable = !(element && array.is_readonly());
        if super::typed_array::has_property(rt, object, key, true)? == Some(true)
            && let Some(value) = super::typed_array::get_property(rt, object, key)?
        {
            return Ok(Some(Property::data(value, writable, true, true)));
        }
        if element {
            return Ok(None);
        }
    }
    let storage = Gc::<Type>::downcast(object)
        .map(super::type_namespace)
        .or_else(|| objects::attrs::existing_dict(rt, object));
    if let Some(storage) = storage {
        return own(rt, storage, key);
    }
    Ok(None)
}

fn save(rt: &mut Rt, target: Gc<Dict>, key: Value, property: Property) -> PyResult<()> {
    let raw = if property.accessor() { Value::UNDEFINED } else { property.value };
    store(rt, target, key, raw)?;
    if property.flags == DEFAULT {
        return forget(rt, target, key);
    }
    let data = metadata(rt, target)?;
    let flags = int_value(i64::from(property.flags));
    if !property.accessor() {
        return dict::setitem(rt, data, key, flags);
    }
    dict::mark_accessor(rt, target);
    rooted(rt, 2, |rt, roots| {
        roots.set(0, property.getter);
        roots.set(1, property.setter);
        let descriptor = tuple::from_slice(rt, &[flags, property.getter, property.setter])?;
        dict::setitem(rt, data, key, descriptor)
    })
}

#[derive(Default)]
struct Descriptor {
    value: Option<Value>,
    getter: Option<Value>,
    setter: Option<Value>,
    enumerable: Option<bool>,
    configurable: Option<bool>,
    writable: Option<bool>,
}

impl Descriptor {
    /// `ToPropertyDescriptor`; `roots` keep the field values alive (a getter may create
    /// them) until the caller stores the result.
    fn parse(rt: &mut Rt, descriptor: Value, roots: &mut RootSlots<'_>) -> PyResult<Self> {
        if !is_js_object(descriptor) {
            return Err(type_error(rt, "Property description must be an object"));
        }
        fn read(rt: &mut Rt, descriptor: Value, field: &'static str) -> PyResult<Option<Value>> {
            let key = name(rt, field)?;
            if has_property(rt, descriptor, key)? {
                get_prop(rt, descriptor, key).map(Some)
            } else {
                Ok(None)
            }
        }
        let enumerable = read(rt, descriptor, "enumerable")?.map(js_truthy);
        let configurable = read(rt, descriptor, "configurable")?.map(js_truthy);
        let value = read(rt, descriptor, "value")?;
        roots.set(0, value.unwrap_or(Value::NONE));
        let writable = read(rt, descriptor, "writable")?.map(js_truthy);
        let getter = read(rt, descriptor, "get")?;
        roots.set(1, getter.unwrap_or(Value::NONE));
        let setter = read(rt, descriptor, "set")?;
        roots.set(2, setter.unwrap_or(Value::NONE));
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

    const fn accessor(&self) -> bool {
        self.getter.is_some() || self.setter.is_some()
    }

    const fn is_data(&self) -> bool {
        self.value.is_some() || self.writable.is_some()
    }

    fn apply(&self, rt: &mut Rt, current: Option<Property>) -> PyResult<Property> {
        let mut property =
            current.unwrap_or_else(|| Property::data(Value::UNDEFINED, false, false, false));
        let change_kind =
            (self.accessor() && !property.accessor()) || (self.is_data() && property.accessor());
        if current.is_some() && !property.configurable() {
            let invalid = || {
                self.configurable == Some(true)
                    || self
                        .enumerable
                        .is_some_and(|enumerable| enumerable != property.enumerable())
                    || change_kind
            };
            let disallowed = invalid()
                || if property.accessor() {
                    self.getter
                        .is_some_and(|getter| !same_value(getter, property.getter))
                        || self
                            .setter
                            .is_some_and(|setter| !same_value(setter, property.setter))
                } else {
                    !property.writable()
                        && (self.writable == Some(true)
                            || self
                                .value
                                .is_some_and(|value| !same_value(value, property.value)))
                };
            if disallowed {
                return Err(type_error(rt, "Cannot redefine non-configurable property"));
            }
        }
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
        Ok(property)
    }
}

fn same_value(a: Value, b: Value) -> bool {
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
        return store(rt, target, key, value);
    }
    let current = own(rt, target, key)?;
    if current.is_none() && !extensible(rt, target) {
        return Err(type_error(
            rt,
            "Cannot define property on a non-extensible object",
        ));
    }
    let descriptor = Descriptor {
        value: Some(value),
        writable: Some(true),
        enumerable: Some(true),
        configurable: Some(true),
        ..Descriptor::default()
    };
    let property = descriptor.apply(rt, current)?;
    save(rt, target, key, property)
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

/// `ValidateAndApplyPropertyDescriptor` from a JS descriptor object (`defineProperty`).
pub(super) fn define(rt: &mut Rt, target: Gc<Dict>, key: Value, descriptor: Value) -> PyResult<()> {
    rooted(rt, 4, |rt, roots| {
        roots.set(3, key);
        let requested = Descriptor::parse(rt, descriptor, roots)?;
        let current = own(rt, target, key)?;
        if current.is_none() && !extensible(rt, target) {
            return Err(type_error(rt, "Cannot define property on a non-extensible object"));
        }
        let property = requested.apply(rt, current)?;
        save(rt, target, key, property)
    })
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
    let property = descriptor.apply(rt, current)?;
    save(rt, target, key, property)
}

/// A strict JS assignment. Descriptor lookups need no calling operation until the selected
/// setter. Python dict subclasses keep their raw mapping store.
pub(super) fn set(rt: &mut Rt, target: Gc<Dict>, key: Value, value: Value) -> PyResult<()> {
    let receiver = target.value(rt);
    if !is_js_dict(rt, receiver) {
        return dict::setitem(rt, target, key, value);
    }
    // An own entry without metadata is a plain writable data property.
    if dict::metadata(target).is_none() && dict::lookup(rt, target, key)?.is_some() {
        return dict::set_js_property(rt, target, key, value);
    }
    let mut current = receiver;
    let mut own_entry = false;
    for _ in 0..MAX_CHAIN {
        // Class prototypes and other non-dict links are not consulted, as before descriptors.
        let Some(storage) = Gc::<Dict>::downcast(current) else { break };
        if let Some(property) = own(rt, storage, key)? {
            if property.accessor() {
                if property.setter.is_undefined() {
                    return Err(type_error(rt, "Cannot set a property which has only a getter"));
                }
                return rooted(rt, 3, |rt, roots| {
                    roots.set(0, property.setter);
                    roots.set(1, receiver);
                    roots.set(2, value);
                    call_this(rt, property.setter, receiver, &[value]).map(drop)
                });
            }
            if !property.writable() {
                return Err(type_error(rt, "Cannot assign to read-only property"));
            }
            own_entry = current == receiver;
            break;
        }
        current = prototype_or_default(rt, storage);
    }
    if !own_entry && !extensible(rt, target) {
        return Err(type_error(rt, "Cannot add property to a non-extensible object"));
    }
    dict::set_js_property(rt, target, key, value)
}

/// `[[Delete]]`; the key's attributes leave with it, so a later plain store is ordinary.
pub(super) fn delete(rt: &mut Rt, target: Gc<Dict>, key: Value) -> PyResult<()> {
    let Some(property) = own(rt, target, key)? else {
        return Ok(());
    };
    if !property.configurable() {
        return Err(type_error(rt, "Cannot delete non-configurable property"));
    }
    dict::delitem(rt, target, key)?;
    forget(rt, target, key)
}

/// Drops `key`'s attributes, if any, after its entry was removed or replaced by plain data.
pub(super) fn forget(rt: &mut Rt, target: Gc<Dict>, key: Value) -> PyResult<()> {
    if let Some(data) = dict::metadata(target)
        && dict::lookup(rt, data, key)?.is_some()
    {
        dict::delitem(rt, data, key)?;
    }
    Ok(())
}

pub(super) fn seal(rt: &mut Rt, target: Gc<Dict>, freeze: bool) -> PyResult<()> {
    prevent_extensions(rt, target)?;
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(target, &mut cursor) {
        let mut property = own(rt, target, key)?.expect("own key");
        property.flags &= !(CONFIGURABLE | if freeze { WRITABLE } else { 0 });
        save(rt, target, key, property)?;
    }
    Ok(())
}

pub(super) fn sealed(rt: &mut Rt, target: Gc<Dict>, frozen: bool) -> PyResult<bool> {
    if extensible(rt, target) {
        return Ok(false);
    }
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(target, &mut cursor) {
        let property = own(rt, target, key)?.expect("own key");
        if property.configurable() || (frozen && !property.accessor() && property.writable()) {
            return Ok(false);
        }
    }
    Ok(true)
}
