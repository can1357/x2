//! JS `WeakMap` and `WeakSet`, and the weak identity map behind them.
//!
//! A [`WeakTable`] maps objects, by identity (their `Value` bits), to values without keeping
//! the objects alive: the collector settles it as an ephemeron table (`gc::EphemeronOps`), so
//! a value is reachable through the table only while its key is reachable some other way,
//! a value that refers to its own key keeps neither alive, and an entry leaves the table in
//! the collection that frees its key, before the key's slot can hold a new object. Nothing
//! calls Python `__hash__`/`__eq__`, and no key gains an attribute or a Python weak
//! reference, so any heap object can be a key, dicts and lists included.
//!
//! `WeakMap` and `WeakSet` are static classes whose instances keep a table in trailing
//! field 0 (`WeakSet` maps each member to `true`). [`new_map`], [`get`] and [`put`] give
//! the runtime's own weak side tables the same storage.

use core::hash::{BuildHasherDefault, Hasher};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::collections::hash_map::Entry;

use abi::Value;
use gc::{CollectionKind, Liveness, Tracer};
use objects::dict::Dict;
use objects::native::{self, NativeObject};
use objects::typeobj::Type;
use objects::{
    BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, instance, object_of, typeops,
};

use super::ops_helpers::get_elem;
use super::{
    bigint, int_value, is_js_instance, is_js_object, new_str, put as put_global, registered,
    symbols, type_error, type_namespace, vm_of,
};
use crate::registry::TypeKey;

/// The internal type of a weak table.
static TABLE_TYPE: TypeKey = TypeKey::new("js.WeakTable");
/// JS `WeakMap`.
static JS_WEAK_MAP_TYPE: TypeKey = TypeKey::new("WeakMap");
/// JS `WeakSet`.
static JS_WEAK_SET_TYPE: TypeKey = TypeKey::new("WeakSet");

/// The field of a `WeakMap`/`WeakSet` holding its table.
const STORAGE: u32 = 0;

/// Hashes object addresses: deterministic and cheap. Addresses are 16-byte aligned, so the
/// low bits carry nothing.
#[derive(Default)]
struct AddressHasher(u64);

impl Hasher for AddressHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(byte);
        }
    }

    fn write_u64(&mut self, bits: u64) {
        self.0 = (bits >> 4).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

/// Entries by the `Value` bits of their key.
type Entries = HashMap<u64, Value, BuildHasherDefault<AddressHasher>>;

/// The storage of one weak table.
struct WeakTable {
    // One authoritative weak entry, not a second copy of a hash-table value.
    // Lexical brands frequently serve just one receiver; its slot needs no
    // per-read hashing or secondary allocation. UNBOUND is never a weak key.
    single: Cell<[Value; 2]>,
    entries: RefCell<Entries>,
    // The `[key, value]` of `entries` a lookup last found: a receiver's private members are
    // read one after another, each through this table. Every change of that entry or its
    // removal (a delete, a sweep) updates or clears it; UNBOUND when none.
    last: Cell<[Value; 2]>,
    // The largest capacity `entries` has reported: what its buckets hold. The reported
    // capacity drops with each tombstone a sweep leaves and recovers as inserts reuse them,
    // while the buckets never shrink, so accounting the live figure would note a change
    // on nearly every insert into a churning table.
    reserved: Cell<usize>,
    // The keys of the `entries` stored since a collection last settled them, or that held
    // a young key or value then: a minor collection settles these alone, since any other
    // entry has an old key and an old or immediate value, which it neither marks nor frees.
    // Repeated stores can name a key more than once; past as many keys as entries (and
    // `TOUCHED_MIN`), `overflow` makes the next collection settle every entry instead.
    touched: RefCell<Vec<u64>>,
    overflow: Cell<bool>,
}

/// The smallest [`WeakTable::touched`] length that overflows; also bounded by the entries.
const TOUCHED_MIN: usize = 64;

impl Default for WeakTable {
    fn default() -> Self {
        Self {
            single: Cell::new([Value::UNBOUND, Value::UNBOUND]),
            entries: RefCell::default(),
            last: Cell::new([Value::UNBOUND, Value::UNBOUND]),
            reserved: Cell::new(0),
            touched: RefCell::default(),
            overflow: Cell::new(false),
        }
    }
}

impl WeakTable {
    #[inline]
    fn get(&self, key: Value) -> Option<Value> {
        let [single, value] = self.single.get();
        if !single.is_unbound() && single == key {
            return Some(value);
        }
        let [last, value] = self.last.get();
        if !last.is_unbound() && last == key {
            return Some(value);
        }
        self.probe(key)
    }

    /// [`Self::get`]'s hash probe, out of line: the inline hits then need no saved registers.
    #[inline(never)]
    fn probe(&self, key: Value) -> Option<Value> {
        let value = self.entries.borrow().get(&key.to_bits()).copied()?;
        self.last.set([key, value]);
        Some(value)
    }

    /// Records a store of `key` into `entries`: its capacity ([`Self::reserved`]) and the
    /// key ([`Self::touched`]).
    fn stored_entry(&self, entries: &Entries, key: Value) {
        self.reserved.set(self.reserved.get().max(entries.capacity()));
        if self.overflow.get() {
            return;
        }
        let mut touched = self.touched.borrow_mut();
        if touched.len() >= entries.len().max(TOUCHED_MIN) {
            self.overflow.set(true);
            touched.clear();
        } else {
            touched.push(key.to_bits());
        }
    }

    fn visit(&self, mut visit: impl FnMut(Value, Value)) {
        let [key, value] = self.single.get();
        if !key.is_unbound() { visit(key, value); }
        for (&key, &value) in self.entries.borrow().iter() { visit(Value::from_bits(key), value); }
    }

    /// Whether `liveness`'s collection settles only the touched entries ([`Self::touched`]).
    fn settles_touched(&self, liveness: &Liveness<'_>) -> bool {
        liveness.kind() == CollectionKind::Minor && !self.overflow.get()
    }
}

// SAFETY: keys and values are weak-key entries settled by `trace_live_entries` and
// `sweep_dead_entries`, which only read liveness and drop entries; every store runs the
// owner's barrier; dropping frees only Rust memory; no GC allocation or Python call
// happens while a `RefCell` borrow is held.
unsafe impl NativeObject for WeakTable {
    const WEAK_KEYS: bool = true;

    fn trace_live_entries(&self, liveness: &Liveness<'_>, tracer: &mut Tracer) {
        let mut settle = |key, value| {
            if liveness.is_live(key) && !liveness.is_live(value) { tracer.value(value); }
        };
        if !self.settles_touched(liveness) {
            return self.visit(settle);
        }
        let [key, value] = self.single.get();
        if !key.is_unbound() { settle(key, value); }
        let entries = self.entries.borrow();
        for key in self.touched.borrow().iter() {
            if let Some(&value) = entries.get(key) { settle(Value::from_bits(*key), value); }
        }
    }

    fn sweep_dead_entries(&self, liveness: &Liveness<'_>) {
        self.last.set([Value::UNBOUND, Value::UNBOUND]);
        let key = self.single.get()[0];
        if !key.is_unbound() && !liveness.is_live(key) {
            self.single.set([Value::UNBOUND, Value::UNBOUND]);
        }
        let young = |key: u64, value: Value| liveness.is_young(Value::from_bits(key)) || liveness.is_young(value);
        let mut entries = self.entries.borrow_mut();
        let mut touched = self.touched.borrow_mut();
        if self.settles_touched(liveness) {
            // Keep the survivors this collection leaves young for the next one to settle.
            touched.retain(|key| {
                let Some(&value) = entries.get(key) else { return false };
                if liveness.is_live(Value::from_bits(*key)) { return young(*key, value); }
                entries.remove(key);
                false
            });
        } else {
            entries.retain(|&key, _| liveness.is_live(Value::from_bits(key)));
            touched.clear();
            touched.extend(entries.iter().filter(|&(&key, &value)| young(key, value)).map(|(&key, _)| key));
            self.overflow.set(false);
        }
    }

    fn external_bytes(&self) -> usize {
        self.reserved.get() * (size_of::<u64>() + size_of::<Value>() + 1)
            + self.touched.borrow().capacity() * size_of::<u64>()
    }
}

/// The surviving entries of a stopped heap's ephemeron table. Both endpoints are
/// deliberately absent from ordinary strong tracing.
pub(crate) fn visit_profile_entries(owner: Value, mut visit: impl FnMut(Value, Value)) {
    if let Some(table) = native::get::<WeakTable>(&owner) {
        table.visit(&mut visit);
    }
}

/// The table payload of `map`, a value made by [`new_map`].
fn table<'a>(rt: &mut Rt, map: &'a Value) -> PyResult<&'a WeakTable> {
    native::get::<WeakTable>(map).ok_or_else(|| type_error(rt, "not a weak table"))
}

/// A new, empty weak identity map for the runtime's own side tables.
///
/// # Errors
/// Propagates allocation failures; raises if the runtime is not installed.
pub(crate) fn new_map(rt: &mut Rt) -> PyResult<Value> {
    let ty = registered(rt, &TABLE_TYPE)?;
    native::alloc(rt, ty, WeakTable::default())
}

/// The inline `[key, value]` pair's offset in this nonmoving native object.
pub(super) fn single_slot(map: Value, key: Value) -> Option<(i64, Value)> {
    let table = native::get::<WeakTable>(&map)?;
    let [seen, value] = table.single.get();
    (seen == key && !key.is_unbound() && table.entries.borrow().is_empty())
        .then(|| ((table.single.as_ptr().addr() - map.addr()) as i64, value))
}

/// Number of live identities in a runtime-owned weak table. Used to bound the
/// number of specializations at one callback call site.
pub(super) fn trusted_len(map: Value) -> usize {
    let table = native::get::<WeakTable>(&map).expect("runtime weak table");
    table.entries.borrow().len() + usize::from(!table.single.get()[0].is_unbound())
}

/// Identity lookup in a runtime-owned weak side table, such as the table
/// created by `js_private` for a lexical brand. No allocation, coercion or GC.
pub(super) fn trusted_get(map: Value, key: Value) -> Option<Value> {
    native::get::<WeakTable>(&map)?.get(key)
}

/// [`trusted_get`] without checking what `map` is.
///
/// # Safety
/// `map` is a live table made by [`new_map`].
#[inline]
pub(super) unsafe fn get_unchecked(map: Value, key: Value) -> Option<Value> {
    // SAFETY: the caller guarantees a table from `new_map`, whose payload is a WeakTable.
    unsafe { native::get_unchecked::<WeakTable>(&map) }.get(key)
}

/// The value `map` holds for the object `key`, if any. Never runs guest code.
///
/// # Errors
/// `TypeError` when `map` is not a weak map from [`new_map`].
pub(crate) fn get(rt: &mut Rt, map: Value, key: Value) -> PyResult<Option<Value>> {
    Ok(table(rt, &map)?.get(key))
}

/// Sets the value `map` holds for the heap object `key`. Never runs guest code.
///
/// # Errors
/// `TypeError` when `map` is not a weak map from [`new_map`] or `key` is not a heap object.
pub(crate) fn put(rt: &mut Rt, map: Value, key: Value, value: Value) -> PyResult<()> {
    if !key.is_heap() {
        return Err(type_error(rt, "weak map keys must be objects"));
    }
    let table = table(rt, &map)?;
    let single = table.single.get()[0];
    if single == key || (single.is_unbound() && table.entries.borrow().is_empty()) {
        table.single.set([key, value]);
    } else {
        let mut entries = table.entries.borrow_mut();
        entries.insert(key.to_bits(), value);
        table.last.set([key, value]);
        table.stored_entry(&entries, key);
    }
    stored(rt, map);
    Ok(())
}

/// Adds `value` for the heap object `key` to the runtime-owned weak table `map` unless it
/// holds one already; whether it did. One probe. Never runs guest code.
pub(super) fn trusted_insert(rt: &mut Rt, map: Value, key: Value, value: Value) -> bool {
    debug_assert!(key.is_heap(), "weak keys are heap objects");
    let table = native::get::<WeakTable>(&map).expect("runtime weak table");
    let [single, _] = table.single.get();
    if single == key && !key.is_unbound() {
        return false;
    }
    {
        let mut entries = table.entries.borrow_mut();
        if single.is_unbound() && entries.is_empty() {
            table.single.set([key, value]);
        } else {
            match entries.entry(key.to_bits()) {
                Entry::Occupied(_) => return false,
                Entry::Vacant(slot) => { slot.insert(value); }
            }
            table.last.set([key, value]);
            table.stored_entry(&entries, key);
        }
    }
    stored(rt, map);
    true
}

/// Removes the entry of `key` from `map`; whether there was one.
fn remove(rt: &mut Rt, map: Value, key: Value) -> PyResult<bool> {
    let table = table(rt, &map)?;
    if !key.is_unbound() && table.single.get()[0] == key {
        table.single.set([Value::UNBOUND, Value::UNBOUND]);
        return Ok(true);
    }
    if table.last.get()[0] == key {
        table.last.set([Value::UNBOUND, Value::UNBOUND]);
    }
    Ok(table.entries.borrow_mut().remove(&key.to_bits()).is_some())
}

/// The barrier and memory accounting after a store into the table `map`.
fn stored(rt: &mut Rt, map: Value) {
    if let Some(object) = object_of(map) {
        rt.barrier_object(object);
    }
    native::sync_external::<WeakTable>(rt, &map);
}

/// Creates the table type, `WeakMap` and `WeakSet`, and adds the two classes to the JS
/// globals. Runs after the well-known symbols exist.
///
/// # Errors
/// Propagates type-creation and allocation failures.
pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let base = rt.ty(BuiltinType::Object);
    let table = typeops::new_static_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "WeakTable",
            module: "js",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods: &[],
        },
        &[base],
    )?;
    vm_of(rt).register_type(&TABLE_TYPE, table);
    let tag_key = symbols::to_string_tag(rt);
    for (key, name, methods) in [
        (&JS_WEAK_MAP_TYPE, "WeakMap", WEAK_MAP_METHODS),
        (&JS_WEAK_SET_TYPE, "WeakSet", WEAK_SET_METHODS),
    ] {
        let mut layout = base.layout();
        layout.fields += 1;
        let ty = super::native_expando::new_type(
            rt,
            &typeops::StaticTypeSpec {
                name,
                module: "js",
                doc: None,
                layout,
                flags: TypeFlags::BASE_TYPE,
                methods,
            },
            &[base],
        )?;
        vm_of(rt).register_type(key, ty);
        let tag = new_str(rt, name)?;
        objects::dict::setitem(rt, type_namespace(ty), tag_key, tag)?;
        put_global(rt, globals, name, ty.value(rt))?;
    }
    Ok(())
}

/// Whether `value` is a `WeakMap` (or an instance of a subclass).
pub(super) fn is_weak_map(rt: &Rt, value: Value) -> bool {
    is_js_instance(rt, value, &JS_WEAK_MAP_TYPE)
}

/// Whether `value` is a `WeakSet` (or an instance of a subclass).
pub(super) fn is_weak_set(rt: &Rt, value: Value) -> bool {
    is_js_instance(rt, value, &JS_WEAK_SET_TYPE)
}

/// Whether `value` can be a weak key: an object or a symbol not made by `Symbol.for`.
pub(super) fn can_be_held_weakly(value: Value) -> bool {
    if symbols::is_symbol_value(value) {
        return !symbols::is_registered(value);
    }
    is_js_object(value) && bigint::integer(value).is_none()
}

/// The table of a `WeakMap` (`set` false) or `WeakSet` receiver.
fn storage(rt: &mut Rt, this: Value, set: bool, method: &str) -> PyResult<Value> {
    let key = if set { &JS_WEAK_SET_TYPE } else { &JS_WEAK_MAP_TYPE };
    if is_js_instance(rt, this, key) {
        let table = instance::field(rt, this, STORAGE);
        if native::get::<WeakTable>(&table).is_some() {
            return Ok(table);
        }
    }
    let class = if set { "WeakSet" } else { "WeakMap" };
    Err(type_error(
        rt,
        format_args!("Method {class}.prototype.{method} called on incompatible receiver"),
    ))
}

fn weak_new(rt: &mut Rt, _this: Value, args: &[Value], _kwnames: Value) -> PyResult<Value> {
    let class = args
        .first()
        .copied()
        .and_then(Gc::<Type>::downcast)
        .ok_or_else(|| type_error(rt, "expected a class as first argument to __new__"))?;
    let object = instance::new(rt, class)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, object);
        let table = new_map(rt)?;
        instance::set_field(rt, object, STORAGE, table);
        Ok(object)
    })
}

/// Feeds each value of the iterable `source` (nothing for `undefined`/`null`) to `each`.
fn for_each_item(
    rt: &mut Rt,
    source: Value,
    each: impl FnMut(&mut Rt, Value) -> PyResult<()>,
) -> PyResult<()> {
    if source.is_none() || source.is_undefined() {
        return Ok(());
    }
    let method = super::control::iterator_property(rt, source)?;
    if method.is_none() {
        return Err(type_error(rt, "object is not iterable"));
    }
    super::control::for_each_value(rt, source, method, each)
}

static WEAK_MAP_METHODS: &[MethodDef] = &[
    MethodDef::static_method("__new__", NativeFn::Keywords(weak_new)),
    MethodDef::method("__init__", NativeFn::JsOneArg(weak_map_init)),
    MethodDef::method("get", NativeFn::JsOneArg(weak_map_get)).with_trace(trace_map_get),
    MethodDef::method("set", NativeFn::JsTwoArgs(weak_map_set)),
    MethodDef::method("has", NativeFn::JsOneArg(weak_map_has)).with_trace(trace_map_has),
    MethodDef::method("delete", NativeFn::JsOneArg(weak_map_delete)),
];

static WEAK_SET_METHODS: &[MethodDef] = &[
    MethodDef::static_method("__new__", NativeFn::Keywords(weak_new)),
    MethodDef::method("__init__", NativeFn::JsOneArg(weak_set_init)),
    MethodDef::method("add", NativeFn::JsOneArg(weak_set_add)),
    MethodDef::method("has", NativeFn::JsOneArg(weak_set_has)).with_trace(trace_set_has),
    MethodDef::method("delete", NativeFn::JsOneArg(weak_set_delete)),
];

fn weak_map_init(rt: &mut Rt, this: Value, iterable: Value) -> PyResult<Value> {
    let target = storage(rt, this, false, "constructor")?;
    for_each_item(rt, iterable, |rt, entry| {
        if !is_js_object(entry) {
            return Err(type_error(rt, "Iterator value is not an entry object"));
        }
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, get_elem(rt, entry, int_value(0))?);
            let value = get_elem(rt, entry, int_value(1))?;
            weak_map_store(rt, target, roots[0], value)
        })
    })?;
    Ok(Value::NONE)
}

fn weak_map_store(rt: &mut Rt, target: Value, key: Value, value: Value) -> PyResult<()> {
    if !can_be_held_weakly(key) {
        return Err(type_error(rt, "Invalid value used as weak map key"));
    }
    put(rt, target, key, value)
}

/// A checked trace probe of the receiver's live table: the entry of the one argument.
/// Any other receiver declines to the method's `TypeError`. Allocates nothing and runs
/// no guest code.
fn trace_probe(rt: &Rt, this: Value, args: &[Value], names: Value, set: bool) -> Option<Option<Value>> {
    let &[key] = args else { return None };
    let class = if set { &JS_WEAK_SET_TYPE } else { &JS_WEAK_MAP_TYPE };
    if !names.is_none() || !is_js_instance(rt, this, class) { return None; }
    let table = instance::field(rt, this, STORAGE);
    Some(native::get::<WeakTable>(&table)?.get(key))
}

fn trace_map_get(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    trace_probe(rt, this, args, names, false).map(|entry| Ok(entry.unwrap_or(Value::UNDEFINED)))
}

fn trace_map_has(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    trace_probe(rt, this, args, names, false).map(|entry| Ok(Value::from_bool(entry.is_some())))
}

fn trace_set_has(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    trace_probe(rt, this, args, names, true).map(|entry| Ok(Value::from_bool(entry.is_some())))
}

fn weak_map_get(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = storage(rt, this, false, "get")?;
    Ok(get(rt, target, key)?.unwrap_or(Value::UNDEFINED))
}

fn weak_map_set(rt: &mut Rt, this: Value, key: Value, value: Value) -> PyResult<Value> {
    let target = storage(rt, this, false, "set")?;
    weak_map_store(rt, target, key, value)?;
    Ok(this)
}

fn weak_map_has(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = storage(rt, this, false, "has")?;
    Ok(Value::from_bool(get(rt, target, key)?.is_some()))
}

fn weak_map_delete(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = storage(rt, this, false, "delete")?;
    Ok(Value::from_bool(remove(rt, target, key)?))
}

fn weak_set_init(rt: &mut Rt, this: Value, iterable: Value) -> PyResult<Value> {
    let target = storage(rt, this, true, "constructor")?;
    for_each_item(rt, iterable, |rt, value| weak_set_store(rt, target, value))?;
    Ok(Value::NONE)
}

fn weak_set_store(rt: &mut Rt, target: Value, value: Value) -> PyResult<()> {
    if !can_be_held_weakly(value) {
        return Err(type_error(rt, "Invalid value used in weak set"));
    }
    put(rt, target, value, Value::TRUE)
}

fn weak_set_add(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let target = storage(rt, this, true, "add")?;
    weak_set_store(rt, target, value)?;
    Ok(this)
}

fn weak_set_has(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let target = storage(rt, this, true, "has")?;
    Ok(Value::from_bool(get(rt, target, value)?.is_some()))
}

fn weak_set_delete(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let target = storage(rt, this, true, "delete")?;
    Ok(Value::from_bool(remove(rt, target, value)?))
}
