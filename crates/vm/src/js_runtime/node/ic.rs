//! The property cache behind [`super::get`], [`super::set`] and [`super::call_method`]: what
//! the JS property protocol found for a key on an instance of a class, so the next instance
//! of that class skips the protocol (the prototype walk, the exotic-object hooks, binding a
//! method only to call it).
//!
//! One per-interpreter table of two-way sets, indexed by the key and the receiver's class
//! version. Only ordinary instances of JS classes outside every exotic family are cached,
//! where the interpreter's own attribute caches apply ([`ops_helpers::uses_python_methods`],
//! as `ops::js_cache` checks them): no proxies, arrays, typed arrays, promises, callables,
//! generators, wrappers of primitives, errors, reparented classes, instance descriptors or
//! `__getattr__`. A class's prototype view is cached by the class's version too (its data
//! members), and plain objects (`{}`, null-prototype tables) read their own entries directly.
//!
//! An entry is valid exactly while the class keeps the version it was made under. Versions
//! are never reused, and every change to what a lookup on the class's instances reads past
//! the instance itself assigns a new one: the class namespace and its bases' (members,
//! descriptors), the prototype views (their key tables, `setPrototypeOf`), an instance
//! descriptor (`INSTANCE_DESCRIPTORS`), and a shared key that shadows a class member. So
//! class-level answers are pinned by the version and their values need no tracing: a hit
//! proves the class, and with it its namespace, alive and unchanged. Each hit checks what
//! the version does not pin: the receiver's own property (its inline slot or symbol pair, or
//! its materialized dict; a bound method the protocol would unbind goes to the protocol),
//! `Object.prototype` lacking a key found nowhere else (answered from a small table of string
//! keys it lacked, each under the guard of its keys then), and an accessor's current getter.
//! Stores go to the receiver's own storage only where no class setter, read-only member or
//! `__setattr__` intercepts them. Keys are traced (an entry compares key identity), and
//! storing one runs the table's barrier.
//!
//! [`ops_helpers::uses_python_methods`]: crate::js_runtime::ops_helpers::uses_python_methods

use core::cell::Cell;

use abi::Value;
use objects::descr::BoundMethod;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{BuiltinType, Gc, PyResult, Rt, Type, TypeFlags, attribute, attrs, instance, mro, native, slots};

use crate::js_runtime::ops_helpers::{canonical_index, get_prop, set_prop, uses_python_methods};
use crate::js_runtime::{
    JS_ARRAY_PROTO_KEY, JS_BUILTINS_KEY, JS_OBJECT_PROTO_KEY, call_this, class_prototype, exact_property_dict, proto_dict_proto, control, function_base, function_props, globals, iterators, state_rt,
    native_expando_cacheable_key, native_expando_receiver, native_expando_storage, properties, symbols,
    type_namespace, type_rt, typed_array, vm_of,
};
use crate::registry::{StateKey, TypeKey};

/// The table holds `2^SET_BITS` sets of two entries.
const SET_BITS: u32 = 11;
const ENTRIES: usize = 2 << SET_BITS;
/// An entry without an own inline slot index.
const NO_INDEX: u32 = u32::MAX;

/// What instances of a class find for a key once their own properties lack it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Every access takes the JS property protocol.
    Generic,
    /// The protocol, unless the receiver has the key itself.
    Own,
    /// The class member `value`, a plain value or a JS function, as a read returns it.
    Member,
    /// The class's native method `value`: a call runs it with the receiver; a read takes the
    /// protocol (it binds a fresh method).
    Method,
    /// Nothing: no class member, no prototype view member, not on `Object.prototype`
    /// (checked at each hit).
    Missing,
    /// The class's JS accessor (a `property` object) `value`, whose getter runs; an own
    /// property never shadows it.
    Getter,
    /// Any other data descriptor `value` of the class (a native getter, a `property`),
    /// read through its `__get__`; as [`Kind::Getter`].
    Descriptor,
    /// A data member `value` read from a prototype view, or a class's `prototype` (the
    /// version is the class's).
    View,
}

#[derive(Clone, Copy)]
struct Entry {
    /// The property key; `UNBOUND` in an empty entry.
    key: Value,
    /// The receiver class's version.
    version: u32,
    kind: Kind,
    /// The string key's shared-key index in the class (its own inline slot), or [`NO_INDEX`].
    index: u32,
    /// The member of [`Kind::Member`], [`Kind::Method`], the getters and [`Kind::View`];
    /// pinned by `version`.
    value: Value,
    /// Whether an own store may go to the receiver's storage: no class setter or read-only
    /// member intercepts it, no `__setattr__`.
    store: bool,
    /// The receiver the entry was made for: the class's instances, its prototype view, or
    /// the class itself (all three share the version).
    receiver: Receiver,
    /// The guarded class uses ordinary Instance storage without a native expando.
    ordinary: bool,
}

/// What an entry's receiver is to the class whose version keys it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Receiver {
    Instance,
    View,
    Class,
}

impl Entry {
    const EMPTY: Self = Self {
        key: Value::UNBOUND,
        version: 0,
        kind: Kind::Generic,
        index: NO_INDEX,
        value: Value::UNDEFINED,
        store: false,
        receiver: Receiver::Instance,
        ordinary: false,
    };

    const fn generic(key: Value, version: u32) -> Self {
        Self { key, version, ..Self::EMPTY }
    }
}

/// The per-interpreter table.
struct Table {
    entries: Box<[Cell<Entry>]>,
    /// Keys `Object.prototype` lacked, each under the guard of its keys at the time
    /// ([`object_prototype_lacks`]), direct-mapped by key.
    absent: Box<[Cell<Absent>]>,
}

/// The absent-keys cache holds `2^ABSENT_BITS` keys.
const ABSENT_BITS: u32 = 9;

/// A key `Object.prototype` lacked while its keys matched `guard`.
#[derive(Clone, Copy)]
struct Absent {
    /// The key; `UNBOUND` in an empty slot.
    key: Value,
    guard: Option<crate::code::DictGuard>,
}

// SAFETY: the keys are the only strong edges and are reported; member values are pinned by
// their class's version (see the module docs). Stores of a key run the owner's barrier.
unsafe impl native::NativeObject for Table {
    fn trace(&self, tracer: &mut gc::Tracer) {
        for key in self.entries.iter().map(|entry| entry.get().key).chain(self.absent.iter().map(|slot| slot.get().key)) {
            if !key.is_unbound() {
                tracer.value(key);
            }
        }
    }
}

static TABLE: StateKey = StateKey::new("js.node.propertyCache");
static TABLE_TYPE: TypeKey = TypeKey::new("js.node.PropertyCache");

/// What a lookup through an entry gives.
enum Hit {
    /// The answer.
    Value(Value),
    /// The class's native method, called with the receiver.
    Method(Value),
    /// The class's JS accessor, whose getter gives the answer.
    Getter(Value),
    /// The class's data descriptor, whose `__get__` gives the answer.
    Descriptor(Value),
    /// The entry applies but cannot answer this receiver: take the protocol.
    Slow,
    /// No entry for this key and class: probe, then take the protocol.
    Miss,
}

/// The table object, made on first use with `roots` rooted across the allocation.
#[inline]
fn table(rt: &mut Rt, roots: [Value; 3]) -> PyResult<Value> {
    let held = state_rt(rt, &TABLE);
    if held.is_unbound() { make(rt, roots) } else { Ok(held) }
}

#[cold]
fn make(rt: &mut Rt, roots: [Value; 3]) -> PyResult<Value> {
    abi::rooted(rt, roots.len(), |rt, held| {
        held.copy_from_slice(0, &roots);
        let ty = match type_rt(rt, &TABLE_TYPE) {
            Some(ty) => ty,
            None => {
                let ty = objects::typeops::new_static_type(rt, &objects::typeops::StaticTypeSpec {
                    name: "PropertyCache",
                    module: "js",
                    doc: None,
                    layout: native::layout(0),
                    flags: TypeFlags::NONE,
                    methods: &[],
                }, &[])?;
                vm_of(rt).register_type(&TABLE_TYPE, ty);
                ty
            }
        };
        let entries = (0..ENTRIES).map(|_| Cell::new(Entry::EMPTY)).collect();
        let absent = (0..1_usize << ABSENT_BITS).map(|_| Cell::new(Absent { key: Value::UNBOUND, guard: None })).collect();
        let table = native::alloc(rt, ty, Table { entries, absent })?;
        vm_of(rt).set_state(&TABLE, table);
        Ok(table)
    })
}

#[inline(always)]
fn payload(held: &Value) -> &Table {
    // SAFETY: only `make` stores under `TABLE`, and it stores a `Table`.
    unsafe { native::get_unchecked::<Table>(held) }
}

/// The two entries (most recent first) that may hold `key` for `version`.
#[inline(always)]
fn ways(table: &Table, key: Value, version: u32, receiver: Receiver) -> &[Cell<Entry>; 2] {
    let mixed = (key.to_bits() ^ (u64::from(version) << 32) ^ receiver as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let index = (mixed >> (64 - SET_BITS)) as usize * 2;
    table.entries[index..index + 2].try_into().expect("two ways")
}

/// The way holding `key` for `version` and `receiver`.
#[inline(always)]
fn matching(ways: &[Cell<Entry>; 2], key: Value, version: u32, receiver: Receiver) -> Option<&Cell<Entry>> {
    ways.iter().find(|way| {
        let entry = way.get();
        entry.key == key && entry.version == version && entry.receiver == receiver
    })
}

/// Stores `entry`, in place of `stale` or else as the most recent way, and runs the barrier.
fn insert(rt: &Rt, held: Value, ways: &[Cell<Entry>; 2], stale: Option<&Cell<Entry>>, entry: Entry) {
    match stale {
        Some(way) => way.set(entry),
        None => {
            ways[1].set(ways[0].get());
            ways[0].set(entry);
        }
    }
    if let Some(object) = objects::object_of(held) {
        rt.barrier_object(object);
    }
}

/// The receiver's own value for `entry`'s key: `Ok(Some)` when it has the key, `Ok(None)`
/// when it lacks it (the class's answer applies), `Err(())` when the protocol must decide
/// (descriptor metadata, a bound method it would unbind).
#[inline(always)]
fn own(rt: &mut Rt, ty: Gc<Type>, entry: &Entry, obj: Value) -> Result<Option<Value>, ()> {
    let found = if let Some(map) = instance_dict(rt, ty, obj) {
        // A materialized instance keeps every own property in its dict.
        if dict::metadata(map).is_some() {
            return Err(());
        }
        entry_of(rt, map, entry.key)?
    } else if let Some(name) = Gc::<Str>::exact(entry.key) {
        let index = if entry.index != NO_INDEX {
            entry.index
        } else if entry.kind == Kind::Missing {
            // A key no class member shadows can join the shared keys under the same version.
            match attrs::key_index(ty, name) {
                Some(index) => index as u32,
                None => return Ok(None),
            }
        } else {
            return Ok(None);
        };
        instance::inline_value(obj, index)
    } else {
        attrs::inline_symbol(obj, entry.key).map(|(_, value)| value).filter(|value| !value.is_unbound())
    };
    match found {
        Some(value) if Gc::<BoundMethod>::downcast(value).is_some() => Err(()),
        found => Ok(found),
    }
}

/// The receiver's instance dict, once materialized.
#[inline(always)]
fn instance_dict(rt: &Rt, ty: Gc<Type>, obj: Value) -> Option<Gc<Dict>> {
    let layout = ty.layout();
    if !layout.has_dict() {
        return None;
    }
    Gc::<Dict>::downcast(instance::field(rt, obj, u32::from(layout.dict_field)))
}

/// `map[key]` without running Python: a direct probe for strings and numbers, the general
/// lookup for symbols (identity-hashed objects, whose hash and equality are native).
/// `Err(())` when that cannot be told.
#[inline(always)]
fn entry_of(rt: &mut Rt, map: Gc<Dict>, key: Value) -> Result<Option<Value>, ()> {
    if !key.is_obj() {
        return dict::lookup_fast(rt, map, key).ok_or(());
    }
    if !symbols::is_symbol_value(key) {
        return Err(());
    }
    match dict::lookup(rt, map, key) {
        Ok(found) => Ok(found),
        Err(_) => {
            rt.clear_exception();
            Err(())
        }
    }
}

/// Whether `Object.prototype`, where a [`Kind::Missing`] walk ends, lacks `key`. A string
/// key it lacked is remembered under the guard of its string keys (a shape or keys version,
/// which every key change replaces, as `ops::js_cache` guards an absent key), so a repeated
/// miss skips the probe.
#[inline(always)]
fn object_prototype_lacks(rt: &mut Rt, key: Value) -> bool {
    let Some(proto) = Gc::<Dict>::exact(state_rt(rt, &JS_OBJECT_PROTO_KEY)) else { return false };
    let held = state_rt(rt, &TABLE);
    let slot = (!held.is_unbound() && key.is_str()).then(|| {
        let index = (key.to_bits().wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - ABSENT_BITS)) as usize;
        &payload(&held).absent[index]
    });
    if let Some(slot) = slot {
        let cached = slot.get();
        if cached.key == key && cached.guard.is_some_and(|guard| guard.matches(proto)) {
            return true;
        }
    }
    let lacks = matches!(entry_of(rt, proto, key), Ok(None));
    if lacks
        && let Some(slot) = slot
        && let Some(guard) = crate::code::DictGuard::new(rt, proto)
    {
        slot.set(Absent { key, guard: Some(guard) });
        if let Some(object) = objects::object_of(held) {
            rt.barrier_object(object);
        }
    }
    lacks
}

/// Looks `obj[key]` up through `entry`, made for `obj`'s class and `key`.
#[inline(always)]
fn lookup(rt: &mut Rt, ty: Gc<Type>, entry: &Entry, obj: Value, call: bool) -> Hit {
    if !entry.ordinary && (typed_array::is_buffer_family(obj) || native_expando_storage(rt, obj).is_some()) {
        return Hit::Slow;
    }
    match entry.kind {
        Kind::Generic => Hit::Slow,
        Kind::View => Hit::Value(entry.value),
        Kind::Getter => Hit::Getter(entry.value),
        Kind::Descriptor => Hit::Descriptor(entry.value),
        Kind::Own | Kind::Member | Kind::Method | Kind::Missing => {
            match own(rt, ty, entry, obj) {
                Ok(Some(value)) => return Hit::Value(value),
                Ok(None) => {}
                Err(()) => return Hit::Slow,
            }
            match entry.kind {
                Kind::Member => Hit::Value(entry.value),
                Kind::Method if call => Hit::Method(entry.value),
                Kind::Missing if object_prototype_lacks(rt, entry.key) => Hit::Value(Value::UNDEFINED),
                // `Object.prototype` gained the key: learn again.
                Kind::Missing => Hit::Miss,
                _ => Hit::Slow,
            }
        }
    }
}

/// `obj[key]` through the entry for `obj`'s class and `key`, probed and stored when absent.
#[inline(always)]
fn find(rt: &mut Rt, obj: Value, key: Value, value: Value, call: bool) -> PyResult<Hit> {
    let ty = rt.type_of(obj);
    // A prototype view and a class are keyed by the class, whose version pins its members.
    let (class, receiver) = if Gc::<instance::Instance>::downcast(obj).is_some() {
        (ty, Receiver::Instance)
    } else if let Some(class) = class_prototype::view_owner(obj) {
        (class, Receiver::View)
    } else if let Some(class) = Gc::<Type>::downcast(obj) {
        (class, Receiver::Class)
    } else {
        (ty, Receiver::Instance)
    };
    let version = class.version.get();
    if version == 0 {
        return Ok(Hit::Slow);
    }
    let held = table(rt, [obj, key, value])?;
    let ways = ways(payload(&held), key, version, receiver);
    let found = matching(ways, key, version, receiver);
    if let Some(way) = found {
        let hit = lookup(rt, ty, &way.get(), obj, call);
        if !matches!(hit, Hit::Miss) {
            return Ok(hit);
        }
    }
    let member = match receiver {
        Receiver::Instance => None,
        Receiver::View => Some(class_prototype::view_member(rt, obj, key).map(|(_, member)| member)),
        Receiver::Class => Some(
            Gc::<Str>::exact(key)
                .is_some_and(|name| string::narrow_units(&name) == Some(b"prototype"))
                .then(|| class_prototype::static_prototype(rt, class))
                .flatten(),
        ),
    };
    let entry = match member {
        None => probe(rt, obj, key, version),
        Some(Some(member)) => Entry { kind: Kind::View, value: member, receiver, ..Entry::generic(key, version) },
        Some(None) => Entry { receiver, ..Entry::generic(key, version) },
    };
    insert(rt, held, ways, found, entry);
    Ok(lookup(rt, ty, &entry, obj, call))
}

/// `type(descriptor).__get__(descriptor, obj, type(obj))`, as the generic attribute read
/// runs a data descriptor.
fn descr_get(rt: &mut Rt, descriptor: Value, obj: Value) -> PyResult<Value> {
    let owner = rt.type_of(obj).value(rt);
    slots::descr_get(rt, descriptor, Some(obj), owner)
}

/// Runs the getter of a [`Hit::Getter`] or [`Hit::Descriptor`]; `None` for other hits.
fn run_getter(rt: &mut Rt, hit: &Hit, obj: Value) -> Option<PyResult<Value>> {
    match *hit {
        // The accessor's current getter: reinitializing a `property` can replace it without
        // a version change.
        Hit::Getter(descriptor) => {
            let getter = class_prototype::getter_function(descriptor)?.value(rt);
            Some(call_this(rt, getter, obj, &[]))
        }
        // The protocol reads a getter's `AttributeError` as no attribute: let it decide.
        Hit::Descriptor(descriptor) => match descr_get(rt, descriptor, obj) {
            Err(_) if rt.catch(objects::Exc::AttributeError) => None,
            result => Some(result),
        },
        _ => None,
    }
}



/// The `length` of a string or an array, which nothing overrides.
#[inline(always)]
fn length(obj: Value, key: Value) -> Option<Value> {
    let count = if let Some(text) = Gc::<Str>::exact(obj) {
        string::utf16_len(text)
    } else {
        objects::list::len(Gc::<objects::list::List>::exact(obj)?)
    };
    let name = Gc::<Str>::exact(key)?;
    (string::narrow_units(&name) == Some(b"length")).then(|| Value::int(count as i64)).flatten()
}

/// `items[key]` of an array without named properties of its own, for a string key that
/// is no index: the data property of `Array.prototype` or, past it, `Object.prototype`
/// (`undefined` when neither has it). `None` for an accessor, a moved `[[Prototype]]`, or
/// when the lookup cannot be told without running Python.
#[inline(always)]
fn array_get(rt: &mut Rt, obj: Value, key: Value) -> Option<Value> {
    array_named_get(rt, Gc::<objects::list::List>::exact(obj)?, key)
}

/// [`array_get`] once `items` is known to be an array.
fn array_named_get(rt: &mut Rt, items: Gc<objects::list::List>, key: Value) -> Option<Value> {
    if objects::list::js_properties(items).is_some() || !key.is_str() || canonical_index(key).is_some() {
        return None;
    }
    let array = Gc::<Dict>::exact(state_rt(rt, &JS_ARRAY_PROTO_KEY))?;
    let object = state_rt(rt, &JS_OBJECT_PROTO_KEY);
    if properties::prototype_or_default(rt, array) != object {
        return None;
    }
    for proto in [array, Gc::<Dict>::exact(object)?] {
        match properties::own(rt, proto, key) {
            Ok(Some(property)) if !property.accessor() => return Some(property.value()),
            Ok(Some(_)) => return None,
            Ok(None) => {}
            Err(_) => {
                rt.clear_exception();
                return None;
            }
        }
    }
    Some(Value::UNDEFINED)
}

/// The storage of a plain JS object (`{}`, `Object.create(proto)`) read or written by a key
/// whose protocol is its entries: no descriptor metadata, not the global object, a string or
/// symbol key other than `Symbol.iterator` (which may live in a slot).
#[inline(always)]
fn plain_object(rt: &Rt, obj: Value, key: Value) -> Option<Gc<Dict>> {
    let map = exact_property_dict(rt, obj)?;
    (obj != state_rt(rt, &JS_BUILTINS_KEY)
        && (key.is_str() || symbols::is_symbol(rt, key) && !control::is_iterator_key(rt, key)))
        .then_some(map)
}

/// Whether the prototype chain of the plain object `obj` lacks `key`: a null prototype, or
/// `Object.prototype` without the key (whose own prototype is null).
fn inherits_nothing(rt: &mut Rt, obj: Value, key: Value) -> bool {
    if Gc::<Str>::exact(key).is_some_and(|name| string::narrow_units(&name) == Some(b"__proto__")) {
        return false;
    }
    let object = state_rt(rt, &JS_OBJECT_PROTO_KEY);
    let proto = if Gc::<Dict>::exact(obj).is_some() { object } else { proto_dict_proto(rt, obj) };
    proto.is_none() || (proto == object && object_prototype_lacks(rt, key))
}

/// `obj[key]` of a plain object, when its entries and its prototype's decide.
#[inline(always)]
fn plain_get(rt: &mut Rt, obj: Value, map: Gc<Dict>, key: Value) -> Option<Value> {
    match entry_of(rt, map, key).ok()? {
        Some(value) => Some(value),
        None => inherits_nothing(rt, obj, key).then_some(Value::UNDEFINED),
    }
}

/// `obj[key]`.
pub(super) fn get(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Value> {
    // A class instance, the usual receiver, is no string, array or plain object.
    if Gc::<instance::Instance>::downcast(obj).is_none() {
        if let Some(length) = length(obj, key) {
            return Ok(length);
        }
        if let Some(value) = array_get(rt, obj, key) {
            return Ok(value);
        }
        if let Some(map) = plain_object(rt, obj, key) {
            return match plain_get(rt, obj, map, key) {
                Some(value) => Ok(value),
                None => get_prop(rt, obj, key),
            };
        }
    }
    let hit = find(rt, obj, key, Value::UNDEFINED, false)?;
    if let Hit::Value(value) = hit {
        return Ok(value);
    }
    if let Some(result) = run_getter(rt, &hit, obj) {
        return result;
    }
    get_prop(rt, obj, key)
}

/// `obj[key]` as the callee of `obj[key](...)`: `(callable, true)` for a class's native
/// method, which the caller runs with `obj` as its receiver.
pub(super) fn method(rt: &mut Rt, obj: Value, key: Value) -> PyResult<(Value, bool)> {
    if Gc::<instance::Instance>::downcast(obj).is_none() {
        if let Some(value) = array_get(rt, obj, key) {
            return Ok((value, false));
        }
        if let Some(map) = plain_object(rt, obj, key) {
            let value = match plain_get(rt, obj, map, key) {
                Some(value) => value,
                None => get_prop(rt, obj, key)?,
            };
            return Ok((value, false));
        }
    }
    let hit = find(rt, obj, key, Value::UNDEFINED, true)?;
    match hit {
        Hit::Value(value) => Ok((value, false)),
        Hit::Method(function) => Ok((function, true)),
        _ => {
            if let Some(result) = run_getter(rt, &hit, obj) {
                return result.map(|value| (value, false));
            }
            get_prop(rt, obj, key).map(|value| (value, false))
        }
    }
}

/// `obj[key] = value`.
pub(super) fn set(rt: &mut Rt, obj: Value, key: Value, value: Value) -> PyResult<()> {
    if Gc::<instance::Instance>::downcast(obj).is_none()
        && let Some(map) = plain_object(rt, obj, key)
    {
        // An own entry is writable data; a new one goes in when nothing inherited intercepts.
        return match entry_of(rt, map, key) {
            Ok(Some(_)) => properties::store_js(rt, map, key, value),
            Ok(None) if inherits_nothing(rt, obj, key) => properties::store_js(rt, map, key, value),
            _ => set_prop(rt, obj, key, value),
        };
    }
    let ty = rt.type_of(obj);
    let version = ty.version.get();
    if version != 0 {
        let held = table(rt, [obj, key, value])?;
        let ways = ways(payload(&held), key, version, Receiver::Instance);
        let entry = match matching(ways, key, version, Receiver::Instance) {
            Some(way) => way.get(),
            None if typed_array::is_buffer_family(obj) || native_expando_receiver(rt, obj) => {
                return set_prop(rt, obj, key, value);
            }
            None => {
                let entry = probe(rt, obj, key, version);
                insert(rt, held, ways, None, entry);
                entry
            }
        };
        if store(rt, ty, &entry, obj, value)? {
            return Ok(());
        }
    }
    set_prop(rt, obj, key, value)
}

/// Stores an own property through `entry`; `false` (nothing stored) leaves it to the protocol.
#[inline(always)]
fn store(rt: &mut Rt, ty: Gc<Type>, entry: &Entry, obj: Value, value: Value) -> PyResult<bool> {
    if !entry.store || entry.receiver != Receiver::Instance
        || !entry.ordinary && (typed_array::is_buffer_family(obj) || native_expando_receiver(rt, obj))
    {
        return Ok(false);
    }
    if matches!(entry.kind, Kind::Getter | Kind::Descriptor) {
        // The class's setter, as the generic store runs it; a refusal (`AttributeError`)
        // goes back to the protocol, which reports it as JS does.
        return match slots::descr_set(rt, entry.value, obj, Some(value)) {
            Ok(()) => Ok(true),
            Err(_) if rt.catch(objects::Exc::AttributeError) => Ok(false),
            Err(raised) => Err(raised),
        };
    }
    if let Some(map) = instance_dict(rt, ty, obj) {
        if dict::metadata(map).is_some() {
            return Ok(false);
        }
        dict::setitem(rt, map, entry.key, value)?;
        return Ok(true);
    }
    let Some(name) = Gc::<Str>::exact(entry.key) else {
        return attrs::try_store_inline_symbol(rt, obj, entry.key, Some(value));
    };
    let index = if entry.index != NO_INDEX {
        entry.index
    } else {
        match attrs::key_index(ty, name) {
            Some(index) => index as u32,
            None => return Ok(false),
        }
    };
    // Overwrites the slot, or appends it as the instance's next one.
    Ok(instance::set_inline_value(rt, obj, index, value))
}

/// Whether `obj` is an instance whose property protocol the cache can describe from its
/// class: an ordinary JS class instance outside every exotic family, without `__getattr__`.
/// Fixed by the class.
fn cacheable(rt: &Rt, obj: Value, ty: Gc<Type>) -> bool {
    class_prototype::ordinary_instance(rt, obj)
        && uses_python_methods(rt, obj)
        && !ty.has_flags(TypeFlags::CUSTOM_GETATTRIBUTE)
        && !ty.has_flags(TypeFlags::HAS_GETATTR)
        && attribute::uses_generic_getattribute(rt, ty)
        && iterators::instance_proto(rt, obj).is_none()
        && globals::wrapper_proto(rt, obj).is_none()
        && function_base::instance_proto(rt, obj).is_none()
        && globals::string_object_data(rt, obj).is_none()
        && !mro::is_subtype(ty, rt.ty(BuiltinType::BaseException))
}

/// True when whether `value` is a descriptor, and which kind, cannot change without its
/// owner's version changing (`attrs::probe_load`'s rule).
fn stable_kind(rt: &Rt, value: Value) -> bool {
    let ty = rt.type_of(value);
    !ty.has_flags(TypeFlags::HEAP_TYPE) && ty.has_flags(TypeFlags::IMMUTABLE)
}

/// Describes `obj[key]` for a receiver outside the ordinary JS class instances whose
/// attribute protocol is still Python's generic one over its class (a native record, a
/// timer): its class's data descriptors and native methods, which the protocol reaches
/// before anything of the receiver's own.
fn native_probe(rt: &mut Rt, obj: Value, ty: Gc<Type>, key: Value, version: u32) -> Entry {
    let generic = Entry::generic(key, version);
    let Some(name) = Gc::<Str>::exact(key) else { return generic };
    if !uses_python_methods(rt, obj)
        || ty.has_flags(TypeFlags::CUSTOM_GETATTRIBUTE)
        || ty.has_flags(TypeFlags::HAS_GETATTR)
        || !attribute::uses_generic_getattribute(rt, ty)
        || class_prototype::ordinary_instance(rt, obj)
        || attrs::existing_dict(rt, obj).is_some()
    {
        return generic;
    }
    string::hash(rt, name);
    let store = !ty.has_flags(TypeFlags::CUSTOM_SETATTR);
    match mro::lookup_cached(rt, ty, name) {
        Some(found) if !stable_kind(rt, found) => generic,
        Some(found) if slots::is_data_descriptor(rt, found) => Entry { kind: Kind::Descriptor, value: found, store, ..generic },
        // Without a dict nothing of the receiver's own shadows a method.
        Some(found) if rt.has_type_flags(found, TypeFlags::METHOD_DESCRIPTOR)
            && (!ty.layout().has_dict() || native_expando_receiver(rt, obj)) => {
            Entry { kind: Kind::Method, value: found, ..generic }
        }
        _ => generic,
    }
}

/// The first namespace of `ty`'s MRO holding the symbol `key`: `Ok(None)` when none does,
/// `Err(())` when telling needs Python.
fn symbol_member(rt: &mut Rt, ty: Gc<Type>, key: Value) -> Result<Option<Value>, ()> {
    for base in mro::mro_types(ty) {
        if let Some(found) = entry_of(rt, type_namespace(base), key)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Describes `obj[key]` for instances of `obj`'s class (version `version`), without running
/// JS or allocating.
fn probe(rt: &mut Rt, obj: Value, key: Value, version: u32) -> Entry {
    let generic = Entry::generic(key, version);
    if native_expando_receiver(rt, obj)
        && !native_expando_cacheable_key(rt, obj, key)
    {
        return generic;
    }
    let ty = rt.type_of(obj);
    if !cacheable(rt, obj, ty) {
        return native_probe(rt, obj, ty, key, version);
    }
    // `cacheable` proves Instance-family storage; typed arrays and raw
    // generators have other families. Native expando enrollment is fixed
    // before instances exist. The class version pins this proof across hits.
    let generic = Entry { ordinary: !ty.js_native_expando.get(), ..generic };
    let store = !ty.has_flags(TypeFlags::CUSTOM_SETATTR);
    let Some(name) = Gc::<Str>::exact(key) else {
        if !symbols::is_symbol(rt, key) || control::is_iterator_key(rt, key) {
            return generic;
        }
        // `symbols::get`: the receiver's own pair, then the first class namespace holding
        // the symbol (through its descriptor protocol), then the prototype views.
        return match symbol_member(rt, ty, key) {
            Err(()) => generic,
            Ok(Some(found)) if !stable_kind(rt, found) => generic,
            Ok(Some(found)) if slots::is_descriptor(rt, found) => {
                Entry { kind: Kind::Own, store: !slots::is_data_descriptor(rt, found), ..generic }
            }
            Ok(Some(found)) => Entry { kind: Kind::Member, value: found, store, ..generic },
            Ok(None) if class_prototype::instance_lookup_misses(rt, ty, key) => {
                Entry { kind: Kind::Missing, store, ..generic }
            }
            Ok(None) => Entry { kind: Kind::Own, store, ..generic },
        };
    };
    string::hash(rt, name);
    if globals::is_stack_key(key) || string::narrow_units(&name).is_some_and(|text| text.starts_with(b"__")) {
        return generic;
    }
    let index = attrs::key_index(ty, name).map_or(NO_INDEX, |index| index as u32);
    let base = Entry { index, store, ..generic };
    match mro::lookup_cached(rt, ty, name) {
        Some(found) if !stable_kind(rt, found) => generic,
        // A data descriptor wins over an own property; stores go through its setter.
        Some(found) if slots::is_data_descriptor(rt, found) => {
            let kind = if class_prototype::ordinary_getter(rt, obj, name).is_some() { Kind::Getter } else { Kind::Descriptor };
            Entry { kind, value: found, store, ..generic }
        }
        Some(found) if rt.has_type_flags(found, TypeFlags::METHOD_DESCRIPTOR) => {
            // A read binds the method and the protocol unbinds a JS function again.
            let kind = if function_props::js_function(found).is_some() { Kind::Member } else { Kind::Method };
            Entry { kind, value: found, ..base }
        }
        Some(found) if slots::is_descriptor(rt, found) => generic,
        Some(found) => Entry { kind: Kind::Member, value: found, ..base },
        // `then` and friends of a Python awaitable come from `Promise.prototype`.
        None if !matches!(string::narrow_units(&name), Some(b"then" | b"catch" | b"finally"))
            && class_prototype::instance_lookup_misses(rt, ty, key) =>
        {
            Entry { kind: Kind::Missing, ..base }
        }
        None => Entry { kind: Kind::Own, ..base },
    }
}
