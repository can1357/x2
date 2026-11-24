//! The property cache behind [`super::get`], [`super::set`] and [`super::call_method`]: what
//! the JS property protocol found for a key on an instance of a class, so the next instance
//! of that class skips the protocol (the prototype walk, the exotic-object hooks, binding a
//! method only to call it).
//!
//! One direct-mapped table per interpreter, indexed by the key and the receiver's class
//! version. Only ordinary instances of JS classes outside every exotic family are cached,
//! where the interpreter's own attribute caches apply ([`ops_helpers::uses_python_methods`],
//! as `ops::js_cache` checks them): no proxies, arrays, typed arrays, promises, callables,
//! generators, wrappers of primitives, errors, reparented classes or instance descriptors.
//!
//! An entry is valid exactly while the class keeps the version it was made under. Versions
//! are never reused, and every change to what a lookup on the class's instances reads past
//! the instance itself assigns a new one: the class namespace and its bases' (members,
//! descriptors), the prototype views (their key tables, `setPrototypeOf`), an instance
//! descriptor (`INSTANCE_DESCRIPTORS`), and a shared key that shadows a class member. So
//! class-level answers are pinned by the version and their values need no tracing: a hit
//! proves the class, and with it its namespace, alive and unchanged. Each hit checks what
//! the version does not pin: the receiver's own inline slot (set, and not a bound method the
//! protocol would unbind), its instance dict (none), its own symbol pair, and the keys of
//! `Object.prototype` for a key found nowhere. A symbol store goes straight to the inline
//! pairs when no class namespace holds a data descriptor under the symbol. Keys are traced
//! (an entry compares key identity), and storing one runs the table's barrier.
//!
//! [`ops_helpers::uses_python_methods`]: crate::js_runtime::ops_helpers::uses_python_methods

use core::cell::Cell;

use abi::Value;
use objects::descr::BoundMethod;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{BuiltinType, Gc, PyResult, Rt, Type, TypeFlags, attribute, attrs, instance, mro, native, slots};

use crate::code::DictGuard;
use crate::js_runtime::ops_helpers::{get_prop, set_prop, uses_python_methods};
use crate::js_runtime::{
    JS_BUILTINS_KEY, JS_OBJECT_PROTO_KEY, class_prototype, exact_property_dict, proto_dict_proto, control, function_base, function_props, globals, iterators, state_rt,
    symbols, type_namespace, type_rt, vm_of,
};
use crate::registry::{StateKey, TypeKey};

/// Entries in the table (a power of two).
const ENTRIES: usize = 4096;
/// An entry without an own inline slot index.
const NO_INDEX: u32 = u32::MAX;

/// What instances of a class find for a key, past their own properties.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Every access takes the JS property protocol.
    Generic,
    /// The class member `value`, a plain value or a JS function, as a read returns it.
    Member,
    /// The class's native method `value`: a call runs it with the receiver; a read takes the
    /// protocol (it binds a fresh method).
    Method,
    /// Nothing, through `Object.prototype` (whose keys `guard` pins).
    Missing,
    /// An own symbol-keyed property in the receiver's inline pairs, else the protocol.
    Symbol,
    /// A data member `value` read from a prototype view (the version is its class's).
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
    /// The member of [`Kind::Member`] and [`Kind::Method`]; pinned by `version`.
    value: Value,
    /// `Object.prototype`'s keys for [`Kind::Missing`].
    guard: Option<DictGuard>,
    /// Whether an own store may go to the inline slot (no setter or read-only member, no
    /// `__setattr__`).
    store: bool,
    /// Made for a prototype view of the class (whose instances share the version).
    view: bool,
}

impl Entry {
    const EMPTY: Self = Self {
        key: Value::UNBOUND,
        version: 0,
        kind: Kind::Generic,
        index: NO_INDEX,
        value: Value::UNDEFINED,
        guard: None,
        store: false,
        view: false,
    };

    const fn generic(key: Value, version: u32) -> Self {
        Self { key, version, ..Self::EMPTY }
    }
}

/// The per-interpreter table.
struct Table {
    entries: Box<[Cell<Entry>]>,
}

// SAFETY: the keys are the only strong edges and are reported; member values are pinned by
// their class's version (see the module docs). Stores of a key run the owner's barrier.
unsafe impl native::NativeObject for Table {
    fn trace(&self, tracer: &mut gc::Tracer) {
        for entry in self.entries.iter() {
            let key = entry.get().key;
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
        let table = native::alloc(rt, ty, Table { entries })?;
        vm_of(rt).set_state(&TABLE, table);
        Ok(table)
    })
}

#[inline(always)]
fn payload(held: &Value) -> &Table {
    // SAFETY: only `make` stores under `TABLE`, and it stores a `Table`.
    unsafe { native::get_unchecked::<Table>(held) }
}

#[inline(always)]
fn slot(table: &Table, key: Value, version: u32, view: bool) -> &Cell<Entry> {
    // A class's view and its instances share the version: apart, they never evict each other.
    let hash = ((key.to_bits() >> 4) as u32) ^ version.wrapping_mul(0x9E37_79B9) ^ u32::from(view);
    &table.entries[(hash ^ (hash >> 15)) as usize & (ENTRIES - 1)]
}

/// The receiver's own value for a string-keyed entry: `Ok(Some)` when it has the key,
/// `Ok(None)` when it lacks it (the class's answer applies), `Err(())` when the protocol
/// must decide (descriptor metadata, a bound method it would unbind).
#[inline(always)]
fn own(rt: &Rt, ty: Gc<Type>, entry: &Entry, obj: Value) -> Result<Option<Value>, ()> {
    let found = if let Some(map) = instance_dict(rt, ty, obj) {
        // A materialized instance keeps every own property in its dict.
        if dict::metadata(map).is_some() {
            return Err(());
        }
        dict::lookup_fast(rt, map, entry.key).ok_or(())?
    } else {
        let index = if entry.index != NO_INDEX {
            entry.index
        } else if entry.kind == Kind::Missing {
            // A key no class member shadows can join the shared keys under the same version.
            let Some(name) = Gc::<Str>::exact(entry.key) else { return Ok(None) };
            match attrs::key_index(ty, name) {
                Some(index) => index as u32,
                None => return Ok(None),
            }
        } else {
            return Ok(None);
        };
        instance::inline_value(obj, index)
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

/// Looks `obj[key]` up through `entry`, made for `obj`'s class and `key`.
#[inline(always)]
fn lookup(rt: &Rt, ty: Gc<Type>, entry: &Entry, obj: Value, call: bool) -> Hit {
    match entry.kind {
        Kind::Generic => Hit::Slow,
        Kind::View => Hit::Value(entry.value),
        Kind::Symbol => {
            let found = match instance_dict(rt, ty, obj) {
                Some(map) if dict::metadata(map).is_none() => dict::lookup_fast(rt, map, entry.key).flatten(),
                Some(_) => None,
                None => attrs::inline_symbol(obj, entry.key).map(|(_, value)| value),
            };
            match found {
                Some(value) if !value.is_unbound() => Hit::Value(value),
                _ => Hit::Slow,
            }
        }
        Kind::Member | Kind::Method | Kind::Missing => {
            match own(rt, ty, entry, obj) {
                Ok(Some(value)) => return Hit::Value(value),
                Ok(None) => {}
                Err(()) => {
                    let why = match instance_dict(rt, ty, obj) {
                        Some(map) if dict::metadata(map).is_some() => "x-meta",
                        Some(map) if dict::lookup_fast(rt, map, entry.key).is_none() => "x-nofast",
                        Some(_) => "x-dictbound",
                        None => "x-bound",
                    };
                    stat(rt, why, obj, entry.key);
                    return Hit::Slow;
                }
            }
            stat(rt, match entry.kind { Kind::Member => "k-member", Kind::Method => "k-method", Kind::Missing => "k-missing", _ => "k-other" }, obj, entry.key);
            match entry.kind {
                Kind::Member => Hit::Value(entry.value),
                Kind::Method if call => Hit::Method(entry.value),
                Kind::Missing => {
                    let matches = Gc::<Dict>::exact(state_rt(rt, &JS_OBJECT_PROTO_KEY))
                        .zip(entry.guard)
                        .is_some_and(|(proto, guard)| guard.matches(proto));
                    // `Object.prototype` changed its keys: learn again.
                    if matches { Hit::Value(Value::UNDEFINED) } else { Hit::Miss }
                }
                _ => Hit::Slow,
            }
        }
    }
}

/// The entry for `obj[key]`'s class, probed and stored when absent; `None` for a class
/// without a version (never cached).
#[inline(always)]
fn find(rt: &mut Rt, obj: Value, key: Value, value: Value, call: bool) -> PyResult<Hit> {
    let ty = rt.type_of(obj);
    // A prototype view is keyed by its class, whose version pins its members.
    let view = Gc::<instance::Instance>::downcast(obj).is_none().then(|| class_prototype::view_owner(obj)).flatten();
    let version = view.map_or(ty, |class| class).version.get();
    if version == 0 {
        return Ok(Hit::Slow);
    }
    let held = table(rt, [obj, key, value])?;
    let cell = slot(payload(&held), key, version, view.is_some());
    let entry = cell.get();
    if entry.key == key && entry.version == version && entry.view == view.is_some() {
        let hit = lookup(rt, ty, &entry, obj, call);
        if !matches!(hit, Hit::Miss) {
            return Ok(hit);
        }
    }
    let entry = if view.is_some() {
        match class_prototype::view_member(rt, obj, key) {
            Some((_, member)) => Entry { kind: Kind::View, value: member, view: true, ..Entry::generic(key, version) },
            None => Entry { view: true, ..Entry::generic(key, version) },
        }
    } else {
        probe(rt, obj, key, version)
    };
    cell.set(entry);
    if let Some(object) = objects::object_of(held) {
        rt.barrier_object(object);
    }
    Ok(lookup(rt, ty, &entry, obj, call))
}

// STATS-BEGIN
thread_local! {
    static STATS: core::cell::RefCell<(u64, std::collections::HashMap<String, u64>)> = Default::default();
}
fn stat(rt: &Rt, what: &str, obj: Value, key: Value) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("X2_IC_STATS").is_some()) {
        return;
    }
    let name = Gc::<Str>::exact(key).map_or_else(|| format!("{:?}", key.to_bits()), crate::js_runtime::rust_text);
    let ty = rt.type_of(obj).display_name().to_string();
    let line = format!("{what} {name} {ty}");
    STATS.with(|cell| {
        let mut stats = cell.borrow_mut();
        *stats.1.entry(line).or_default() += 1;
        stats.0 += 1;
        if stats.0 % 2000 == 0 {
            let mut all: Vec<_> = stats.1.iter().collect();
            all.sort_by(|a, b| b.1.cmp(a.1));
            let text: String = all.iter().map(|(k, v)| format!("{v} {k}\n")).collect();
            let _ = std::fs::write("/tmp/x2-port/icstats.txt", text);
        }
    });
}

fn why(rt: &Rt, obj: Value, ty: Gc<Type>) -> &'static str {
    if !class_prototype::ordinary_instance(rt, obj) { return "g-notinst"; }
    if !uses_python_methods(rt, obj) { return "g-nopymeth"; }
    if ty.has_flags(TypeFlags::CUSTOM_GETATTRIBUTE) || !attribute::uses_generic_getattribute(rt, ty) { return "g-getattr"; }
    if iterators::instance_proto(rt, obj).is_some() || globals::wrapper_proto(rt, obj).is_some() || function_base::instance_proto(rt, obj).is_some() { return "g-proto"; }
    if globals::string_object_data(rt, obj).is_some() { return "g-str"; }
    if mro::is_subtype(ty, rt.ty(BuiltinType::BaseException)) { return "g-exc"; }
    "g-key"
}
// STATS-END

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
fn inherits_nothing(rt: &Rt, obj: Value, key: Value) -> bool {
    if Gc::<Str>::exact(key).is_some_and(|name| string::narrow_units(&name) == Some(b"__proto__")) {
        return false;
    }
    let object = state_rt(rt, &JS_OBJECT_PROTO_KEY);
    let proto = if Gc::<Dict>::exact(obj).is_some() { object } else { proto_dict_proto(rt, obj) };
    proto.is_none()
        || (proto == object
            && Gc::<Dict>::exact(object).is_some_and(|map| matches!(dict::find_fast(rt, map, key), Some(None))))
}

/// `obj[key]` of a plain object, when its entries and its prototype's decide.
#[inline(always)]
fn plain_get(rt: &Rt, obj: Value, map: Gc<Dict>, key: Value) -> Option<Value> {
    match dict::lookup_fast(rt, map, key)? {
        Some(value) => Some(value),
        None => inherits_nothing(rt, obj, key).then_some(Value::UNDEFINED),
    }
}

/// `obj[key]`.
pub(super) fn get(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Value> {
    if let Some(map) = plain_object(rt, obj, key) {
        return match plain_get(rt, obj, map, key) {
            Some(value) => { stat(rt, "hit-dict", obj, key); Ok(value) }
            None => { stat(rt, "slow-dict", obj, key); get_prop(rt, obj, key) }
        };
    }
    match find(rt, obj, key, Value::UNDEFINED, false)? {
        Hit::Value(value) => { stat(rt, "hit", obj, key); Ok(value) }
        _ => { stat(rt, "slow-get", obj, key); get_prop(rt, obj, key) }
    }
}

/// `obj[key]` as the callee of `obj[key](...)`: `(callable, true)` for a class's native
/// method, which the caller runs with `obj` as its receiver.
pub(super) fn method(rt: &mut Rt, obj: Value, key: Value) -> PyResult<(Value, bool)> {
    if let Some(map) = plain_object(rt, obj, key) {
        let value = match plain_get(rt, obj, map, key) {
            Some(value) => value,
            None => get_prop(rt, obj, key)?,
        };
        return Ok((value, false));
    }
    match find(rt, obj, key, Value::UNDEFINED, true)? {
        Hit::Value(value) => { stat(rt, "hit", obj, key); Ok((value, false)) }
        Hit::Method(function) => { stat(rt, "hit", obj, key); Ok((function, true)) }
        _ => { stat(rt, "slow-call", obj, key); get_prop(rt, obj, key).map(|value| (value, false)) }
    }
}

/// `obj[key] = value`.
pub(super) fn set(rt: &mut Rt, obj: Value, key: Value, value: Value) -> PyResult<()> {
    if let Some(map) = plain_object(rt, obj, key) {
        // An own entry is writable data; a new one goes in when nothing inherited intercepts.
        return match dict::find_fast(rt, map, key) {
            Some(Some(_)) => dict::set_js_property(rt, map, key, value),
            Some(None) if inherits_nothing(rt, obj, key) => dict::set_js_property(rt, map, key, value),
            _ => set_prop(rt, obj, key, value),
        };
    }
    let ty = rt.type_of(obj);
    let version = ty.version.get();
    if version != 0 {
        let held = table(rt, [obj, key, value])?;
        let cell = slot(payload(&held), key, version, false);
        let mut entry = cell.get();
        if entry.key != key || entry.version != version || entry.view {
            entry = probe(rt, obj, key, version);
            cell.set(entry);
            if let Some(object) = objects::object_of(held) {
                rt.barrier_object(object);
            }
        }
        if store(rt, ty, &entry, obj, value)? {
            stat(rt, "hit-set", obj, key);
            return Ok(());
        }
    }
    stat(rt, "slow-set", obj, key);
    set_prop(rt, obj, key, value)
}

/// Stores an own property through `entry`; `false` (nothing stored) leaves it to the protocol.
#[inline(always)]
fn store(rt: &mut Rt, ty: Gc<Type>, entry: &Entry, obj: Value, value: Value) -> PyResult<bool> {
    if !entry.store || entry.kind == Kind::Generic {
        return Ok(false);
    }
    if let Some(map) = instance_dict(rt, ty, obj) {
        if dict::metadata(map).is_some() {
            return Ok(false);
        }
        dict::setitem(rt, map, entry.key, value)?;
        return Ok(true);
    }
    if entry.kind == Kind::Symbol {
        return attrs::try_store_inline_symbol(rt, obj, entry.key, Some(value));
    }
    let index = if entry.index != NO_INDEX {
        entry.index
    } else {
        match Gc::<Str>::exact(entry.key).and_then(|name| attrs::key_index(ty, name)) {
            Some(index) => index as u32,
            None => return Ok(false),
        }
    };
    // Overwrites the slot, or appends it as the instance's next one.
    Ok(instance::set_inline_value(rt, obj, index, value))
}

/// Whether `obj` is an instance whose property protocol the cache can describe from its
/// class: an ordinary JS class instance outside every exotic family. Fixed by the class.
fn cacheable(rt: &Rt, obj: Value, ty: Gc<Type>) -> bool {
    class_prototype::ordinary_instance(rt, obj)
        && uses_python_methods(rt, obj)
        && !ty.has_flags(TypeFlags::CUSTOM_GETATTRIBUTE)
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

/// Whether a store of the symbol `key` on instances of `ty` is an own inline store
/// (`symbols::set`): the first namespace of the MRO holding `key` (if any) holds no data
/// descriptor, nor a value that could become one without a version change.
fn plain_symbol_store(rt: &Rt, ty: Gc<Type>, key: Value) -> bool {
    for base in mro::mro_types(ty) {
        match dict::lookup_fast(rt, type_namespace(base), key) {
            Some(None) => {}
            Some(Some(found)) => return stable_kind(rt, found) && !slots::is_data_descriptor(rt, found),
            None => return false,
        }
    }
    true
}

/// Describes `obj[key]` for instances of `obj`'s class (version `version`), without running
/// JS or allocating.
fn probe(rt: &mut Rt, obj: Value, key: Value, version: u32) -> Entry {
    let generic = Entry::generic(key, version);
    let ty = rt.type_of(obj);
    if !cacheable(rt, obj, ty) {
        stat(rt, why(rt, obj, ty), obj, key);
        return generic;
    }
    stat(rt, &format!("probe@{version}"), obj, key);
    let store = !ty.has_flags(TypeFlags::CUSTOM_SETATTR);
    let Some(name) = Gc::<Str>::exact(key) else {
        if symbols::is_symbol(rt, key) && !control::is_iterator_key(rt, key) {
            return Entry { kind: Kind::Symbol, store: plain_symbol_store(rt, ty, key), ..generic };
        }
        return generic;
    };
    string::hash(rt, name);
    if globals::is_stack_key(key) || string::narrow_units(&name).is_some_and(|text| text.starts_with(b"__")) {
        return generic;
    }
    let index = attrs::key_index(ty, name).map_or(NO_INDEX, |index| index as u32);
    let base = Entry { index, store, ..generic };
    match mro::lookup_cached(rt, ty, name) {
        Some(found) if !stable_kind(rt, found) || slots::is_data_descriptor(rt, found) => { stat(rt, "g-datadesc", obj, key); generic }
        Some(found) if rt.has_type_flags(found, TypeFlags::METHOD_DESCRIPTOR) => {
            // A read binds the method and the protocol unbinds a JS function again.
            let kind = if function_props::js_function(found).is_some() { Kind::Member } else { Kind::Method };
            Entry { kind, value: found, ..base }
        }
        Some(found) if slots::is_descriptor(rt, found) => { stat(rt, "g-desc", obj, key); generic }
        Some(found) => Entry { kind: Kind::Member, value: found, ..base },
        None => {
            // `then` and friends of a Python awaitable come from `Promise.prototype`.
            let awaitable = matches!(string::narrow_units(&name), Some(b"then" | b"catch" | b"finally"));
            let proto = Gc::<Dict>::exact(state_rt(rt, &JS_OBJECT_PROTO_KEY));
            match proto {
                Some(proto)
                    if !awaitable
                        && class_prototype::instance_lookup_misses(rt, ty, name)
                        && matches!(dict::find_fast(rt, proto, key), Some(None)) =>
                {
                    match DictGuard::new(rt, proto) {
                        Some(guard) => Entry { kind: Kind::Missing, guard: Some(guard), ..base },
                        None => generic,
                    }
                }
                _ => { stat(rt, "g-missing", obj, key); generic }
            }
        }
    }
}
