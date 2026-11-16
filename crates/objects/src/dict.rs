//! Compact insertion-ordered dictionaries, live views, and read-only mapping proxies.

use core::cell::Cell;
use core::ptr::null_mut;

use abi::{GcHeader, ObjKind, Value};
use gc::Tracer;

use crate::attribute;
use crate::compare;
use crate::error::{ErrArg, Exc, PyResult};
use crate::float;
use crate::hashing;
use crate::intern;
use crate::repr::repr as object_repr;
use crate::string::{self, Str};
use crate::{
    BuiltinType, Gc, HeapObject, InstanceLayout, Name, Rt, Slot, Type, ValueCell, call, tuple,
};

mod index;
mod methods;
mod proxy;
mod views;

#[cfg(test)]
mod cache_tests;

use index::width as index_width;

const EMPTY: usize = usize::MAX;
const DUMMY: usize = usize::MAX - 1;

#[derive(Clone, Copy)]
enum EntryKind {
    Strings,
    General,
}

#[derive(Clone, Copy)]
struct Entry {
    hash: i64,
    key: Value,
    value: Value,
}

/// An ordered mapping with compact bucket indices and either string or general entries.
#[repr(C)]
pub struct Dict {
    header: GcHeader,
    used: Cell<usize>,
    entries_len: Cell<usize>,
    entries_cap: Cell<usize>,
    usable: Cell<usize>,
    slots: Cell<usize>,
    indices: Cell<*mut u8>,
    entries: Cell<*mut Value>,
    general: Cell<bool>,
    /// Globally unique within this runtime after each key/storage change; zero is uncacheable.
    pub keys_version: Cell<u32>,
    mutations: Cell<u64>,
}

// SAFETY: C layout, header first, zero cells are valid; the storage buffer and all live
// entries are traced.
unsafe impl HeapObject for Dict {
    const KIND: ObjKind = ObjKind::Dict;

    fn trace(&self, tracer: &mut Tracer) {
        // One heap buffer holds the entries followed by the index table (`rebuild`).
        tracer.buffer(self.entries.get());
        for index in 0..self.entries_len.get() {
            let entry = self.entry_unhashed(index);
            if !entry.key.is_missing() {
                tracer.value(entry.key);
                tracer.value(entry.value);
            }
        }
    }
}

impl Dict {
    const fn entry_words(&self) -> usize {
        if self.general.get() { 3 } else { 2 }
    }

    const fn entry_unhashed(&self, index: usize) -> Entry {
        // SAFETY: callers pass an initialized entry index, and copy before any callback.
        unsafe {
            let p = self.entries.get().add(index * self.entry_words());
            if self.general.get() {
                Entry {
                    hash: p.cast::<i64>().read(),
                    key: p.add(1).read(),
                    value: p.add(2).read(),
                }
            } else {
                Entry {
                    hash: 0,
                    key: p.read(),
                    value: p.add(1).read(),
                }
            }
        }
    }

    fn entry(&self, rt: &Rt, index: usize) -> Entry {
        let mut entry = self.entry_unhashed(index);
        entry.hash = self.entry_hash(rt, entry);
        entry
    }

    #[inline]
    fn entry_hash(&self, rt: &Rt, entry: Entry) -> i64 {
        if self.general.get() || entry.key.is_missing() {
            entry.hash
        } else {
            string::hash(
                rt,
                Gc::<Str>::downcast(entry.key).expect("string-only table"),
            )
        }
    }

    fn bucket(&self, slot: usize) -> usize {
        // SAFETY: probes supply slots within this initialized index allocation.
        unsafe { index::load(self.indices.get(), slot, index_width(self.slots.get())) }
    }

    const fn set_bucket(&self, slot: usize, entry: usize) {
        // SAFETY: probes supply slots within this exclusively owned index allocation.
        unsafe {
            index::store(
                self.indices.get(),
                slot,
                index_width(self.slots.get()),
                entry,
            );
        };
    }

    fn changed(&self, rt: &mut Rt) {
        self.keys_version.set(rt.new_type_version());
        self.mutations.set(self.mutations.get().wrapping_add(1));
    }
}

fn store_entry(rt: &Rt, dict: Gc<Dict>, index: usize, entry: Entry) {
    // SAFETY: index is reserved in the owner's buffer and no safepoint separates store and barrier.
    unsafe {
        let p = dict.entries.get().add(index * dict.entry_words());
        if dict.general.get() {
            p.cast::<i64>().write(entry.hash);
            p.add(1).write(entry.key);
            p.add(2).write(entry.value);
        } else {
            p.write(entry.key);
            p.add(1).write(entry.value);
        }
    }
    rt.barrier(dict);
}

fn rebuild(rt: &mut Rt, dict: Gc<Dict>, slots: usize, kind: EntryKind) -> PyResult<()> {
    let general = matches!(kind, EntryKind::General);
    let width = index_width(slots);
    let cap = slots / 3 * 2 + (slots % 3) * 2 / 3;
    let words = if general { 3 } else { 2 };
    // One heap buffer: `cap * words` entry words, then the index table (alignment 1).
    let entry_bytes = cap * words * size_of::<Value>();
    let storage = rt.heap_buffer::<u8>(entry_bytes + slots * width)?;
    let entries = storage.cast::<Value>();
    // SAFETY: the index table starts right after the entries, inside the buffer.
    let indices = unsafe { storage.add(entry_bytes) };
    // Buffer allocation cannot invoke Python; the original table remains published until
    // copying ends, and nothing allocates before the new buffer is published.
    // SAFETY: fills every byte of the fresh index buffer with the EMPTY representation.
    unsafe { indices.as_ptr().write_bytes(0xff, slots * width) };
    let old_len = dict.entries_len.get();
    let mut live = 0;
    for index in 0..old_len {
        let entry = dict.entry(rt, index);
        if entry.key.is_missing() {
            continue;
        }
        // SAFETY: live < cap, fresh buffer; old table still roots these values.
        unsafe {
            let p = entries.as_ptr().add(live * words);
            if general {
                p.cast::<i64>().write(entry.hash);
                p.add(1).write(entry.key);
                p.add(2).write(entry.value);
            } else {
                p.write(entry.key);
                p.add(1).write(entry.value);
            }
        }
        live += 1;
    }
    dict.indices.set(indices.as_ptr());
    dict.entries.set(entries.as_ptr());
    dict.slots.set(slots);
    dict.entries_cap.set(cap);
    dict.entries_len.set(live);
    dict.usable.set(cap - live);
    dict.general.set(general);
    rt.barrier(dict);
    for index in 0..live {
        let hash = dict.entry(rt, index).hash;
        let mut probe = Probe::new(hash, slots);
        loop {
            let slot = probe.slot;
            if dict.bucket(slot) == EMPTY {
                dict.set_bucket(slot, index);
                break;
            }
            probe.advance();
        }
    }
    // The old buffer is no longer reported, so the collector reclaims it.
    dict.changed(rt);
    Ok(())
}

struct Probe {
    slot: usize,
    perturb: usize,
    mask: usize,
}

impl Probe {
    const fn new(hash: i64, slots: usize) -> Self {
        Self {
            slot: hash as usize & (slots - 1),
            perturb: hash as usize,
            mask: slots - 1,
        }
    }

    const fn advance(&mut self) {
        self.perturb >>= 5;
        self.slot = self
            .slot
            .wrapping_mul(5)
            .wrapping_add(self.perturb)
            .wrapping_add(1)
            & self.mask;
    }
}

#[derive(Clone, Copy)]
enum Location {
    Found { slot: usize, entry: usize },
    Vacant(usize),
    Empty,
}

fn locate(rt: &mut Rt, dict: Gc<Dict>, key: Value, hash: i64) -> PyResult<Location> {
    'restart: loop {
        if dict.slots.get() == 0 {
            return Ok(Location::Empty);
        }
        let epoch = dict.mutations.get();
        let mut probe = Probe::new(hash, dict.slots.get());
        let mut vacancy = None;
        loop {
            let slot = probe.slot;
            let index = dict.bucket(slot);
            match index {
                EMPTY => return Ok(Location::Vacant(vacancy.unwrap_or(slot))),
                DUMMY => {
                    vacancy.get_or_insert(slot);
                }
                _ => {
                    // Identity first: the stored hash of a string-only table is the key's
                    // cached hash, read only when identity fails.
                    let entry = dict.entry_unhashed(index);
                    if entry.key == key {
                        return Ok(Location::Found { slot, entry: index });
                    }
                    if dict.entry_hash(rt, entry) == hash {
                        let equal = compare::eq(rt, entry.key, key)?;
                        if dict.mutations.get() != epoch {
                            continue 'restart;
                        }
                        if equal {
                            return Ok(Location::Found { slot, entry: index });
                        }
                    }
                }
            }
            probe.advance();
        }
    }
}

/// Hashes a mapping key or set element, adding CPython 3.14's contextual unhashable hint.
#[inline]
pub(crate) fn container_hash(rt: &mut Rt, key: Value, context: &'static str) -> PyResult<i64> {
    if let Some(hash) = fast_key_hash(rt, key) {
        return Ok(hash);
    }
    keyed_hash(rt, key, context)
}

/// [`container_hash`] for keys that need the hash protocol.
#[cold]
fn keyed_hash(rt: &mut Rt, key: Value, context: &'static str) -> PyResult<i64> {
    match hashing::hash(rt, key) {
        Ok(hash) => Ok(hash),
        Err(error) => {
            if rt.pending_matches(Exc::TypeError) {
                let message = match rt.pending_arg() {
                    ErrArg::Static(text) => Some(*text),
                    ErrArg::Text(text) => Some(&**text),
                    _ => None,
                };
                if let Some(message) = message.filter(|m| m.starts_with("unhashable type:")) {
                    let message = format!(
                        "cannot use '{}' as a {context} ({message})",
                        rt.type_name(key)
                    );
                    return Err(rt.raise(Exc::TypeError, message));
                }
            }
            Err(error)
        }
    }
}

/// Registers dictionary storage, iterators, views, and mappingproxy methods.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<Dict>();
    rt.register_kind::<DictIter>();
    rt.set_builtin_layout(
        BuiltinType::Dict,
        InstanceLayout {
            basic_size: size_of::<Dict>() as u32,
            ..InstanceLayout::family(ObjKind::Dict)
        },
    );
    rt.set_builtin_methods(BuiltinType::Dict, methods::METHODS);
    for id in [
        BuiltinType::DictKeyIterator,
        BuiltinType::DictValueIterator,
        BuiltinType::DictItemIterator,
        BuiltinType::DictReverseKeyIterator,
        BuiltinType::DictReverseValueIterator,
        BuiltinType::DictReverseItemIterator,
    ] {
        rt.set_builtin_layout(
            id,
            InstanceLayout {
                basic_size: size_of::<DictIter>() as u32,
                ..InstanceLayout::family(ObjKind::DictIter)
            },
        );
        rt.set_builtin_methods(id, methods::ITER_METHODS);
    }
    views::init(rt);
    proxy::init(rt);
    Ok(())
}

/// Allocates an empty dict of the given dict subtype, including its declared instance fields.
pub fn new_with_type(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Gc<Dict>> {
    let dict = rt.alloc::<Dict>(ty, size_of::<Dict>())?;
    dict.keys_version.set(rt.new_type_version());
    Ok(dict)
}

/// Creates an empty exact dictionary without invoking Python.
pub fn new(rt: &mut Rt) -> PyResult<Value> {
    let dict = {
        let mapping_arg_0 = rt.ty(BuiltinType::Dict);
        new_with_type(rt, mapping_arg_0)
    }?;
    Ok(dict.value(rt))
}

/// Number of active entries.
pub fn len(dict: Gc<Dict>) -> usize {
    dict.used.get()
}

fn next_entry(dict: Gc<Dict>, cursor: &mut usize) -> Option<Entry> {
    while *cursor < dict.entries_len.get() {
        let entry = dict.entry_unhashed(*cursor);
        *cursor += 1;
        if !entry.key.is_missing() {
            return Some(entry);
        }
    }
    None
}

/// Returns the next live entry at `cursor`, without hashing, callbacks, or allocation.
pub fn next_item(dict: Gc<Dict>, cursor: &mut usize) -> Option<(Value, Value)> {
    next_entry(dict, cursor).map(|entry| (entry.key, entry.value))
}

/// Returns a live key and its cached hash without running Python.
pub(crate) fn next_key_hash(rt: &Rt, dict: Gc<Dict>, cursor: &mut usize) -> Option<(Value, i64)> {
    next_entry(dict, cursor).map(|entry| (entry.key, dict.entry_hash(rt, entry)))
}

fn direct_source(rt: &Rt, source: Value) -> Option<Gc<Dict>> {
    let dict = Gc::<Dict>::downcast(source)?;
    (source.is_dict() || dict.ty().slot(Slot::Iter) == rt.ty(BuiltinType::Dict).slot(Slot::Iter))
        .then_some(dict)
}

/// Implements mapping-only dictionary unpacking, replacing `AttributeError` without chaining it.
pub fn update_mapping(rt: &mut Rt, target: Gc<Dict>, source: Value) -> PyResult<()> {
    let result = if let Some(dict) = direct_source(rt, source) {
        methods::merge_dict(rt, target, dict)
    } else {
        let name = rt.name(Name::Keys);
        match attribute::getattr(rt, source, name) {
            Ok(keys) => methods::merge_keys(rt, target, source, keys),
            Err(error) => Err(error),
        }
    };
    match result {
        Err(_) if rt.catch(Exc::AttributeError) => Err(rt.raise(
            Exc::TypeError,
            format_args!("'{}' object is not a mapping", rt.type_name(source)),
        )),
        other => other,
    }
}

/// Looks up a key, preserving misses as an internal non-exception result.
pub fn lookup(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> PyResult<Option<Value>> {
    let hash = container_hash(rt, key, "dict key")?;
    lookup_known_hash(rt, dict, key, hash)
}

/// Looks up a key whose Python hash was already computed by the caller.
pub fn lookup_known_hash(
    rt: &mut Rt,
    dict: Gc<Dict>,
    key: Value,
    hash: i64,
) -> PyResult<Option<Value>> {
    Ok(match locate(rt, dict, key, hash)? {
        Location::Found { entry, .. } => Some(dict.entry_unhashed(entry).value),
        _ => None,
    })
}

fn str_entry(dict: Gc<Dict>, key: Gc<Str>) -> Option<usize> {
    if dict.slots.get() == 0 {
        return None;
    }
    if let Some(hash) = string::cached_hash(key) {
        let mut probe = Probe::new(hash, dict.slots.get());
        loop {
            let index = dict.bucket(probe.slot);
            if index == EMPTY {
                return None;
            }
            if index != DUMMY {
                let entry = dict.entry_unhashed(index);
                if let Some(candidate) = Gc::<Str>::downcast(entry.key)
                    && (candidate == key
                        || (string::cached_hash(candidate).is_none_or(|cached| cached == hash)
                            && string::eq(candidate, key)))
                {
                    return Some(index);
                }
            }
            probe.advance();
        }
    }
    for index in 0..dict.entries_len.get() {
        let entry = dict.entry_unhashed(index);
        if let Some(candidate) = Gc::<Str>::downcast(entry.key)
            && (candidate == key || string::eq(candidate, key))
        {
            return Some(index);
        }
    }
    None
}

#[inline]
fn entry_value(dict: Gc<Dict>, index: usize) -> Value {
    let words = dict.entry_words();
    // SAFETY: callers supply a live entry index obtained from a validated lookup/cache.
    unsafe { dict.entries.get().add(index * words + words - 1).read() }
}

#[inline]
fn set_entry_value(rt: &Rt, dict: Gc<Dict>, index: usize, value: Value) {
    let words = dict.entry_words();
    // SAFETY: callers supply a live entry; no allocation or Python call occurs here.
    let slot = unsafe { dict.entries.get().add(index * words + words - 1) };
    // SAFETY: this initialized value slot belongs to the live entry.
    if unsafe { slot.read() } != value {
        // SAFETY: the owner exclusively owns the slot; no references into its buffer escape.
        unsafe { slot.write(value) };
        rt.barrier(dict);
        dict.mutations.set(dict.mutations.get().wrapping_add(1));
    }
}

/// Probes an exact string without Python calls or allocation.
pub fn get_str(dict: Gc<Dict>, key: Gc<Str>) -> Option<Value> {
    str_entry(dict, key).map(|index| entry_value(dict, index))
}

/// Finds a string-key entry without Python or allocation; oversized indices cannot be cached.
pub fn str_entry_index(dict: Gc<Dict>, key: Gc<Str>) -> Option<u32> {
    str_entry(dict, key).and_then(|index| u32::try_from(index).ok())
}

/// Loads the live value at a version-guarded string-key entry index.
///
/// # Safety
/// `index` came from `str_entry_index` on this same dict, and its recorded nonzero
/// `keys_version` still matches. Every deletion, insertion, and layout change changes that
/// version; zero is never a valid cache guard, even when two reads both return zero.
#[inline]
pub unsafe fn value_at(dict: Gc<Dict>, index: u32) -> Value {
    entry_value(dict, index as usize)
}

/// The address of a live entry's value slot, for a cache that reads it after its version
/// guard.
///
/// It stays valid, and keeps meaning that entry, while `dict.keys_version` is
/// unchanged: the entry storage moves or is freed only in `rebuild` and `clear`, which both
/// assign a new version (an empty dict has no entries to point at).
///
/// # Safety
/// The same conditions as [`value_at`]; the pointer is only read, never written (stores go
/// through [`set_value_at`] for the barrier).
#[inline(always)]
pub unsafe fn value_slot(dict: Gc<Dict>, index: u32) -> *const Value {
    let words = dict.entry_words();
    // SAFETY: a live entry index lies within the entry storage.
    unsafe { dict.entries.get().add(index as usize * words + words - 1) }
}

/// Replaces a version-guarded entry value with a barrier, preserving its key version.
///
/// # Safety
/// The same live-entry and matching nonzero-version conditions as `value_at` must hold.
#[inline]
pub unsafe fn set_value_at(rt: &Rt, dict: Gc<Dict>, index: u32, value: Value) {
    set_entry_value(rt, dict, index as usize, value);
}

/// The hash of an immediate number or exact string, computed without Python; `None` for
/// every other key.
#[inline]
pub(crate) fn fast_key_hash(rt: &Rt, key: Value) -> Option<i64> {
    if key.is_int_or_bool() {
        Some(hashing::reserve(key.as_int()))
    } else if key.is_float() {
        Some(float::hash(key.as_f64()))
    } else {
        Gc::<Str>::exact(key).map(|text| string::hash(rt, text))
    }
}

/// `candidate == key` when both are immediate numbers or exact strings (no Python runs);
/// `None` when the general protocol is needed.
#[inline]
pub(crate) fn fast_key_eq(candidate: Value, key: Value) -> Option<bool> {
    if candidate.is_int_or_bool() {
        if key.is_int_or_bool() {
            return Some(candidate.int_eq(key));
        }
        return Some(key.is_float() && candidate.as_int() as f64 == key.as_f64());
    }
    if candidate.is_float() {
        if key.is_float() {
            return Some(candidate.as_f64() == key.as_f64());
        }
        return Some(key.is_int_or_bool() && candidate.as_f64() == key.as_int() as f64);
    }
    if let Some(candidate) = Gc::<Str>::exact(candidate) {
        return Some(Gc::<Str>::exact(key).is_some_and(|key| string::eq(candidate, key)));
    }
    if candidate.is_bigint() && (key.is_int_or_bool() || key.is_str()) {
        // Canonical big ints are outside the immediate range; neither case can be equal.
        return Some(false);
    }
    None
}

/// Probes immediate numbers or exact strings without allocation or Python callbacks.
///
/// `None` is a guard miss (unsupported key or required user equality); `Some(None)` is a
/// genuine miss. No pointers into the backing table survive this call.
#[inline]
pub fn lookup_fast(rt: &Rt, dict: Gc<Dict>, key: Value) -> Option<Option<Value>> {
    let hash = fast_key_hash(rt, key)?;
    if dict.slots.get() == 0 {
        return Some(None);
    }
    let mut probe = Probe::new(hash, dict.slots.get());
    loop {
        let index = dict.bucket(probe.slot);
        if index == EMPTY {
            return Some(None);
        }
        if index != DUMMY {
            let entry = dict.entry(rt, index);
            if entry.key == key {
                return Some(Some(entry.value));
            }
            if entry.hash == hash && fast_key_eq(entry.key, key)? {
                return Some(Some(entry.value));
            }
        }
        probe.advance();
    }
}

/// Implements subscription, including a subclass's `__missing__` hook.
pub fn getitem(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> PyResult<Value> {
    if let Some(value) = lookup(rt, dict, key)? {
        return Ok(value);
    }
    if dict.ty() != rt.ty(BuiltinType::Dict)
        && let Some(method) = dict.ty().slot(Slot::Missing)
    {
        let this = dict.value(rt);
        return call::call_method_value(rt, method, this, &[key], Value::NONE);
    }
    Err(rt.raise(Exc::KeyError, key))
}

/// Inserts or replaces a value, keeping the original equal key and insertion position.
pub fn setitem(rt: &mut Rt, dict: Gc<Dict>, key: Value, value: Value) -> PyResult<()> {
    let hash = container_hash(rt, key, "dict key")?;
    setitem_known_hash(rt, dict, key, value, hash)
}

/// Inserts using a precomputed Python hash.
pub fn setitem_known_hash(
    rt: &mut Rt,
    dict: Gc<Dict>,
    key: Value,
    value: Value,
    hash: i64,
) -> PyResult<()> {
    match locate(rt, dict, key, hash)? {
        Location::Found { entry, .. } => {
            set_entry_value(rt, dict, entry, value);
            Ok(())
        }
        vacant => insert_absent(rt, dict, key, value, hash, vacant),
    }
}

fn insert_absent(
    rt: &mut Rt,
    dict: Gc<Dict>,
    key: Value,
    value: Value,
    hash: i64,
    vacant: Location,
) -> PyResult<()> {
    let general = dict.general.get() || !key.is_str();
    let slot = if dict.usable.get() == 0 || general != dict.general.get() {
        // Deleted entries and popitem do not restore append credits. Rebuilding only when
        // those credits run out preserves CPython's observable iterator cursor positions.
        let minimum = dict
            .used
            .get()
            .checked_mul(3)
            .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
        let slots = minimum
            .max(8)
            .checked_next_power_of_two()
            .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
        let kind = if general {
            EntryKind::General
        } else {
            EntryKind::Strings
        };
        rebuild(rt, dict, slots, kind)?;
        let mut probe = Probe::new(hash, slots);
        while dict.bucket(probe.slot) != EMPTY {
            probe.advance();
        }
        probe.slot
    } else {
        let Location::Vacant(slot) = vacant else {
            unreachable!("allocated table")
        };
        slot
    };
    let index = dict.entries_len.get();
    dict.usable.set(dict.usable.get() - 1);
    store_entry(rt, dict, index, Entry { hash, key, value });
    dict.entries_len.set(index + 1);
    dict.set_bucket(slot, index);
    dict.used.set(dict.used.get() + 1);
    dict.changed(rt);
    Ok(())
}

fn remove_at(rt: &mut Rt, dict: Gc<Dict>, slot: usize, index: usize) -> Entry {
    let old = dict.entry_unhashed(index);
    store_entry(
        rt,
        dict,
        index,
        Entry {
            hash: 0,
            key: Value::MISSING,
            value: Value::MISSING,
        },
    );
    dict.set_bucket(slot, DUMMY);
    dict.used.set(dict.used.get() - 1);
    dict.changed(rt);
    old
}

fn pop_key(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> PyResult<Option<Value>> {
    let hash = container_hash(rt, key, "dict key")?;
    pop_known_hash(rt, dict, key, hash)
}

/// Removes a key using its precomputed hash, returning its value or a non-exception miss.
pub fn pop_known_hash(
    rt: &mut Rt,
    dict: Gc<Dict>,
    key: Value,
    hash: i64,
) -> PyResult<Option<Value>> {
    Ok(match locate(rt, dict, key, hash)? {
        Location::Found { slot, entry } => Some(remove_at(rt, dict, slot, entry).value),
        _ => None,
    })
}

/// Copies dict storage into an exact dict without calling overridden iteration or key hashing.
pub fn copy(rt: &mut Rt, dict: Gc<Dict>) -> PyResult<Value> {
    methods::copy_dict(rt, dict)
}

/// Deletes a resolved entry only if its current value passes a non-Python predicate.
pub fn delitem_if(
    rt: &mut Rt,
    mapping: Gc<Dict>,
    key: Value,
    predicate: impl FnOnce(&Rt, Value) -> bool,
) -> PyResult<bool> {
    let hash = container_hash(rt, key, "dict key")?;
    let Location::Found { slot, entry } = locate(rt, mapping, key, hash)? else {
        return Ok(false);
    };
    let value = mapping.entry_unhashed(entry).value;
    if !predicate(rt, value) {
        return Ok(false);
    }
    remove_at(rt, mapping, slot, entry);
    Ok(true)
}

/// Deletes a key or raises `KeyError` for a miss.
pub fn delitem(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> PyResult<()> {
    if pop_key(rt, dict, key)?.is_some() {
        Ok(())
    } else {
        Err(rt.raise(Exc::KeyError, key))
    }
}

/// Tests membership with the full hash/equality protocol.
pub fn contains(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> PyResult<bool> {
    Ok(lookup(rt, dict, key)?.is_some())
}

/// Empties dict storage directly, bypassing subclass overrides; iterators observe the mutation.
pub fn clear(rt: &mut Rt, dict: Gc<Dict>) {
    dict.indices.set(null_mut());
    dict.entries.set(null_mut());
    let slots = dict.slots.replace(0);
    dict.entries_cap.set(0);
    dict.entries_len.set(0);
    dict.used.set(0);
    dict.usable.set(0);
    dict.general.set(false);
    if slots != 0 {
        dict.changed(rt);
    }
}

/// Compares mappings without depending on insertion order.
pub fn eq(rt: &mut Rt, a: Gc<Dict>, b: Gc<Dict>) -> PyResult<bool> {
    rt.check_native_stack(" in comparison")?;
    if a == b {
        return Ok(true);
    }
    if len(a) != len(b) {
        return Ok(false);
    }
    let mut index = 0;
    while index < a.entries_len.get() {
        let entry = a.entry(rt, index);
        index += 1;
        if entry.key.is_missing() {
            continue;
        }
        let Some(value) = lookup_known_hash(rt, b, entry.key, entry.hash)? else {
            return Ok(false);
        };
        if !compare::eq(rt, entry.value, value)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Builds the recursive dictionary representation.
pub fn repr(rt: &mut Rt, dict: Gc<Dict>) -> PyResult<Value> {
    let this = dict.value(rt);
    let result = rt.repr_guard(this, |rt| {
        let mut text = Vec::<u32>::new();
        text.push(u32::from('{'));
        let mut index = 0;
        let mut first = true;
        while index < dict.entries_len.get() {
            let entry = dict.entry_unhashed(index);
            index += 1;
            if entry.key.is_missing() {
                continue;
            }
            if !first {
                text.extend([u32::from(','), u32::from(' ')]);
            }
            first = false;
            append_repr(rt, &mut text, entry.key)?;
            text.extend([u32::from(':'), u32::from(' ')]);
            append_repr(rt, &mut text, entry.value)?;
        }
        text.push(u32::from('}'));
        string::from_code_points(rt, &text)
    })?;
    match result {
        Some(value) => Ok(value),
        None => string::from_str(rt, "{...}"),
    }
}

fn append_repr(rt: &mut Rt, text: &mut Vec<u32>, value: Value) -> PyResult<()> {
    let rendered = object_repr(rt, value)?;
    text.extend(string::code_points(
        Gc::<Str>::downcast(rendered).expect("repr is a string"),
    ));
    Ok(())
}

/// Builds an iterator reduction using the interpreter's actual `builtins.iter`.
pub(crate) fn iterator_reduction(rt: &mut Rt, items: Value) -> PyResult<Value> {
    let builtins = rt.import_module("builtins")?;
    let name = intern::intern_static(rt, "iter")?;
    let iter = attribute::getattr(rt, builtins, name)?;
    let args = tuple::from_slice(rt, &[items])?;
    tuple::from_slice(rt, &[iter, args])
}

enum IterEntry {
    Item(Entry),
    End,
    KeysChanged,
}

fn iter_entry(
    dict: Gc<Dict>,
    ty: BuiltinType,
    cursor: &mut usize,
    remaining: &mut isize,
) -> IterEntry {
    let reverse = is_reverse(ty);
    loop {
        let index = if reverse {
            if *cursor == 0 {
                return IterEntry::End;
            }
            let index = *cursor - 1;
            if index >= dict.entries_len.get() {
                return IterEntry::End;
            }
            *cursor = index;
            index
        } else {
            let index = *cursor;
            if index >= dict.entries_len.get() {
                return IterEntry::End;
            }
            *cursor = index + 1;
            index
        };
        let entry = dict.entry_unhashed(index);
        if entry.key.is_missing() {
            continue;
        }
        if !reverse && *remaining == 0 {
            return IterEntry::KeysChanged;
        }
        *remaining -= 1;
        return IterEntry::Item(entry);
    }
}

fn iter_value(rt: &mut Rt, ty: BuiltinType, entry: Entry) -> PyResult<Value> {
    match ty {
        BuiltinType::DictValueIterator | BuiltinType::DictReverseValueIterator => Ok(entry.value),
        BuiltinType::DictItemIterator | BuiltinType::DictReverseItemIterator => {
            tuple::from_slice(rt, &[entry.key, entry.value])
        }
        _ => Ok(entry.key),
    }
}

/// A forward or reverse dictionary iterator over keys, values, or items.
#[repr(C)]
pub struct DictIter {
    header: GcHeader,
    dict: ValueCell,
    size: Cell<usize>,
    cursor: Cell<usize>,
    remaining: Cell<isize>,
    failed: Cell<bool>,
}

// SAFETY: C layout, zero valid, and the sole object reference is traced.
unsafe impl HeapObject for DictIter {
    const KIND: ObjKind = ObjKind::DictIter;
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.dict.get());
    }
}

fn new_iter(rt: &mut Rt, dict: Gc<Dict>, ty: BuiltinType) -> PyResult<Value> {
    let it = rt.alloc::<DictIter>(rt.ty(ty), size_of::<DictIter>())?;
    it.dict.set(rt, it, dict.value(rt));
    it.size.set(len(dict));
    it.remaining.set(len(dict) as isize);
    if is_reverse(ty) {
        it.cursor.set(dict.entries_len.get());
    }
    Ok(it.value(rt))
}

const fn is_reverse(ty: BuiltinType) -> bool {
    matches!(
        ty,
        BuiltinType::DictReverseKeyIterator
            | BuiltinType::DictReverseValueIterator
            | BuiltinType::DictReverseItemIterator
    )
}

/// Creates a forward iterator over keys.
pub fn iter(rt: &mut Rt, dict: Gc<Dict>) -> PyResult<Value> {
    new_iter(rt, dict, BuiltinType::DictKeyIterator)
}

/// Scans the current entries array, checking size and forward-iteration overproduction.
pub fn iter_next(rt: &mut Rt, it: Gc<DictIter>) -> PyResult<Option<Value>> {
    let Some(dict) = Gc::<Dict>::downcast(it.dict.get()) else {
        return Ok(None);
    };
    if it.failed.get() || len(dict) != it.size.get() {
        it.failed.set(true);
        return Err(rt.raise(
            Exc::RuntimeError,
            "dictionary changed size during iteration",
        ));
    }
    let ty = it.ty().builtin.get().expect("builtin iterator type");
    let mut cursor = it.cursor.get();
    let mut remaining = it.remaining.get();
    let entry = iter_entry(dict, ty, &mut cursor, &mut remaining);
    it.cursor.set(cursor);
    it.remaining.set(remaining);
    match entry {
        IterEntry::Item(entry) => iter_value(rt, ty, entry).map(Some),
        IterEntry::End => {
            it.dict.set_immediate(Value::NONE);
            Ok(None)
        }
        IterEntry::KeysChanged => {
            it.dict.set_immediate(Value::NONE);
            Err(rt.raise(
                Exc::RuntimeError,
                "dictionary keys changed during iteration",
            ))
        }
    }
}
