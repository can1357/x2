//! The insertion-ordered SameValueZero table behind JS `Map` and `Set`.
//!
//! A Python dict cannot back these collections soundly: its probes run Python `__hash__` and
//! `__eq__` (dict-backed JS objects are unhashable or compare by content, `True == 1`), and
//! growth compacts the entry positions a running `forEach` or iterator stands on. This table
//! hashes and compares keys in Rust without calling Python: exact strings by content, BigInts
//! by exact value, every other key by its [`Key::new`]-normalized `Value` bits (identity for
//! objects, SameValueZero for numbers, `true` distinct from `1`).
//!
//! Entries stay in insertion order in one vector; a deletion leaves a hole until the table
//! compacts. Each entry carries an increasing sequence number, so a [`Cursor`] that saw
//! compaction or `clear` resumes at the first entry at or after its next sequence number:
//! entries added during iteration are visited, deleted ones are not.
//!
//! The slot and position of the last key found or appended are remembered: a second probe of
//! the identical key (`m.set(k, m.get(k) + 1)`, `has` then `delete`) skips the probe. A head
//! position bounds the leading holes an LRU eviction leaves, so a fresh iterator starts at the
//! first live entry, and compaction keeps the entry and index allocations of a table that
//! deletes as fast as it appends. At most one slot still points to a deleted entry. An
//! append can reuse that slot rather than closing and reopening the same probe chain.

use std::cell::{Cell, RefCell};
use std::mem::{offset_of, size_of};

use abi::Value;
use gc::Tracer;
use objects::compare::RichOp;
use objects::native::{self, NativeObject};
use objects::string::{self, Str};
use objects::{ErrArg, Exc, Gc, PyResult, Rt, int, numeric, object_of};

use super::super::{bigint, number_value, ops_helpers, symbols};

/// An index slot holding no entry.
const EMPTY: u32 = u32::MAX;
pub(super) const HASH_MULTIPLIER: i64 = 0x9e37_79b9_7f4a_7c15_u64 as i64;
pub(super) const HASH_SHIFT: i64 = 29;
/// Holes tolerated before a removal compacts the entries.
const MIN_COMPACT_HOLES: usize = 16;

/// A key in the table's normalized form with its hash.
#[derive(Clone, Copy)]
pub(super) struct Key {
    value: Value,
    hash: u64,
}

impl Key {
    /// Normalizes `value` for SameValueZero: `-0` becomes `+0`, every NaN the positive
    /// canonical one, integral floats the ints JS numbers use, and exact Python ints outside
    /// the immediate range the JS number they convert to.
    pub(super) fn new(rt: &mut Rt, value: Value) -> Self {
        match Self::fast(rt, value) {
            Some(key) => key,
            None => {
                let number = bigint::to_f64(rt, value);
                Self::hashed(rt, normalize_number(number))
            }
        }
    }

    /// [`Key::new`] through a shared runtime, `None` for an exact Python int beyond `i128`
    /// (whose conversion may overflow).
    #[inline]
    pub(super) fn fast(rt: &Rt, value: Value) -> Option<Self> {
        // The commonest key needs no normalization and hashes by its bits.
        if value.is_int() {
            return Some(Self::mix(value, value.to_bits()));
        }
        Some(Self::hashed(rt, Self::normalize_fast(value)?))
    }

    pub(super) fn normalize_fast(value: Value) -> Option<Value> {
        Some(if value.is_float() {
            normalize_number(value.as_f64())
        } else if value.is_bigint() {
            // `as` rounds to nearest, ties to even, as the full conversion does.
            normalize_number(int::small(value)? as f64)
        } else {
            value
        })
    }

    /// A normalized key with its hash.
    fn hashed(rt: &Rt, value: Value) -> Self {
        let raw = if let Some(text) = Gc::<Str>::exact(value) {
            string::hash(rt, text) as u64
        } else if let Some(integer) = bigint::integer(value) {
            int::hash(integer) as u64
        } else {
            value.to_bits()
        };
        Self::mix(value, raw)
    }

    /// The key `value` with its hash spread from `raw`.
    #[inline(always)]
    const fn mix(value: Value, raw: u64) -> Self {
        let mixed = raw.wrapping_mul(HASH_MULTIPLIER as u64);
        Self { value, hash: mixed ^ (mixed >> HASH_SHIFT) }
    }

    /// The normalized key, the one a `Map`/`Set` stores and reports.
    pub(super) const fn value(self) -> Value {
        self.value
    }
}

fn normalize_number(number: f64) -> Value {
    if number == 0.0 {
        number_value(0.0)
    } else if number.is_nan() {
        Value::from_f64(f64::NAN)
    } else {
        number_value(number)
    }
}

/// SameValueZero on normalized keys.
fn same_key(a: Value, b: Value) -> bool {
    if a.to_bits() == b.to_bits() {
        return true;
    }
    if let (Some(x), Some(y)) = (Gc::<Str>::exact(a), Gc::<Str>::exact(b)) {
        return string::eq(x, y);
    }
    let (Some(x), Some(y)) = (int::js_object(a), int::js_object(b)) else {
        return false;
    };
    // A value that fits `i128` is always stored inline, so an inline and a wide BigInt differ.
    match (x.inline(), y.inline()) {
        (Some(x), Some(y)) => x == y,
        (None, None) => match (bigint::integer(a), bigint::integer(b)) {
            (Some(x), Some(y)) => numeric::compare(x, y, RichOp::Eq),
            _ => false,
        },
        _ => false,
    }
}

struct Entry {
    /// `Value::UNBOUND` for a deleted entry.
    key: Value,
    value: Cell<Value>,
    hash: u64,
    seq: u64,
}

impl Entry {
    const fn is_live(&self) -> bool {
        !self.key.is_unbound()
    }
}

/// A position in a table's insertion order that survives mutation.
#[derive(Clone, Copy, Debug, Default)]
pub struct Cursor {
    /// The smallest sequence number not yet visited.
    seq: u64,
    /// The entry position to resume at, valid while the table's `epoch` is unchanged.
    pos: usize,
    epoch: u64,
}

/// One bit per live entry; higher levels mark nonempty words in the level below.
struct LiveIndex(Vec<Vec<u64>>);

impl LiveIndex {
    fn full(mut count: usize) -> Self {
        debug_assert_ne!(count, 0);
        let mut levels = Vec::new();
        loop {
            let len = count.div_ceil(64);
            let mut words = vec![u64::MAX; len];
            if !count.is_multiple_of(64) {
                words[len - 1] = (1 << (count % 64)) - 1;
            }
            levels.push(words);
            if len == 1 {
                return Self(levels);
            }
            count = len;
        }
    }

    fn insert(&mut self, mut pos: usize) {
        let mut level = 0;
        loop {
            let word = pos / 64;
            if level == self.0.len() {
                // A new root above a filled lower level also covers its original word 0.
                let first = self.0.last().is_some_and(|children| children[0] != 0);
                self.0.push(vec![u64::from(first)]);
            }
            let words = &mut self.0[level];
            if word == words.len() {
                words.push(0);
            }
            let old = words[word];
            words[word] |= 1 << (pos % 64);
            if old != 0 || (level + 1 == self.0.len() && word == 0) {
                break;
            }
            level += 1;
            pos = word;
        }
    }

    fn remove(&mut self, mut pos: usize) {
        for words in &mut self.0 {
            let word = &mut words[pos / 64];
            *word &= !(1 << (pos % 64));
            if *word != 0 {
                break;
            }
            pos /= 64;
        }
    }

    fn successor(&self, mut pos: usize) -> Option<usize> {
        for (level, words) in self.0.iter().enumerate() {
            let word = pos / 64;
            let bits = words.get(word)? & (u64::MAX << (pos % 64));
            if bits != 0 {
                pos = word * 64 + bits.trailing_zeros() as usize;
                for children in self.0[..level].iter().rev() {
                    pos = pos * 64 + children[pos].trailing_zeros() as usize;
                }
                return Some(pos);
            }
            pos = word + 1;
        }
        None
    }

    fn bytes(&self) -> usize {
        self.0.capacity() * size_of::<Vec<u64>>()
            + self.0.iter().map(|words| words.capacity() * size_of::<u64>()).sum::<usize>()
    }
}

/// Stable fields for JIT readers; the `Vec` internals are not part of the JIT layout.
/// A zero mask means there is no allocated slot buffer.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TraceLayout {
    mask: usize,
    slots: *const u32,
    entries: *const Entry,
}

/// Entry stride and offsets of the key, value and hash words.
pub(super) const TRACE_ENTRY_LAYOUT: [i64; 4] = [
    size_of::<Entry>() as i64,
    offset_of!(Entry, key) as i64,
    offset_of!(Entry, value) as i64,
    offset_of!(Entry, hash) as i64,
];

/// The storage of one `Map` or `Set`.
#[derive(Default)]
pub(super) struct Table {
    /// Entries in insertion order, deleted ones as holes.
    entries: RefCell<Vec<Entry>>,
    /// Linear-probing index of entry positions. A power of two, with at most half its slots
    /// live plus one indexed hole, or empty.
    slots: RefCell<Vec<u32>>,
    /// One-based slot of the last deletion, or zero. Its entry holds no key or value.
    hole: Cell<usize>,
    /// Built when a cursor first encounters a hole, then discarded by compaction.
    live_index: RefCell<Option<LiveIndex>>,
    live: Cell<usize>,
    /// The `(slot, entry position)` the last lookup found or the last append filled: a probe
    /// of the identical key (a `get` then `set`, a `has` then `delete`) checks it first.
    /// Once slots exist, the hint names a live entry or has position `EMPTY`.
    /// Deletion, clear and reindexing invalidate it before they return.
    hint: Cell<(usize, u32)>,
    /// No live entry precedes this position, so a fresh cursor starts here.
    head: Cell<usize>,
    next_seq: Cell<u64>,
    /// Counts the times entry positions moved (compaction, `clear`).
    epoch: Cell<u64>,
    trace_layout: Cell<TraceLayout>,
}

// SAFETY: `trace` reports every key and value of the entries; every store of a key or value
// runs the owner's barrier; dropping frees only Rust memory, and no GC allocation or Python
// call happens while a `RefCell` borrow is held.
unsafe impl NativeObject for Table {
    fn trace(&self, tracer: &mut Tracer) {
        for entry in self.entries.borrow().iter().filter(|entry| entry.is_live()) {
            tracer.value(entry.key);
            tracer.value(entry.value.get());
        }
    }

    fn external_bytes(&self) -> usize {
        self.entries.borrow().capacity() * size_of::<Entry>()
            + self.slots.borrow().capacity() * size_of::<u32>()
            + self.live_index.borrow().as_ref().map_or(0, LiveIndex::bytes)
    }
}

/// The table payload of a storage value made by [`super::storage`].
pub(super) fn of(storage: &Value) -> &Table {
    native::get::<Table>(storage).expect("a Map/Set table")
}

/// The first index slot from `hash`.
const fn home(hash: u64, mask: usize) -> usize {
    hash as usize & mask
}

impl Table {
    /// Publishes the buffer addresses after growth, compaction or clear and before the
    /// interpreter can reenter compiled code. In-place key and value changes need no update.
    fn refresh_trace_layout(&self) {
        let slots = self.slots.borrow();
        self.trace_layout.set(TraceLayout {
            mask: slots.len().saturating_sub(1),
            slots: slots.as_ptr(),
            entries: self.entries.borrow().as_ptr(),
        });
    }

    /// Buffer layout offsets from the native storage object's header.
    pub(super) fn trace_layout(&self, storage: Value) -> [i64; 3] {
        let base = (self.trace_layout.as_ptr().addr() - storage.addr()) as i64;
        [
            base + offset_of!(TraceLayout, mask) as i64,
            base + offset_of!(TraceLayout, slots) as i64,
            base + offset_of!(TraceLayout, entries) as i64,
        ]
    }

    /// A bit-identical hit or a definite miss, without filling the interpreter's hint.
    /// An unallocated table or a same-hash collision requiring equality keeps the helper.
    pub(super) fn trace_identity_hit(&self, key: Key) -> Option<bool> {
        let slots = self.slots.borrow();
        let mask = slots.len().checked_sub(1).filter(|&mask| mask != 0)?;
        let entries = self.entries.borrow();
        let mut slot = home(key.hash, mask);
        loop {
            let pos = slots[slot];
            if pos == EMPTY {
                return Some(false);
            }
            let entry = &entries[pos as usize];
            if entry.hash == key.hash {
                return (entry.key.to_bits() == key.value.to_bits()).then_some(true);
            }
            slot = (slot + 1) & mask;
        }
    }

    /// Number of live entries.
    pub(super) fn len(&self) -> usize {
        self.live.get()
    }

    /// The index slot and entry position of `key`, or the first EMPTY bucket
    /// (zero for an unallocated table). An indexed hole doesn't terminate the probe.
    #[inline]
    fn probe(&self, key: Key) -> Result<(usize, usize, &Entry), usize> {
        // SAFETY: Table is thread-confined. No caller holds a mutable borrow of either
        // buffer on entry, and comparison neither allocates nor reenters the runtime.
        // Callers consume the entry before mutating either buffer; only its value Cell
        // may be written through the returned reference.
        let (slots, entries) = unsafe { (&*self.slots.as_ptr(), &*self.entries.as_ptr()) };
        let mask = slots.len().checked_sub(1).ok_or(0_usize)?;
        let (slot, pos) = self.hint.get();
        if pos != EMPTY {
            // SAFETY: a nonempty table's hint is either cleared or names a live entry.
            let entry = unsafe { entries.get_unchecked(pos as usize) };
            if entry.key.to_bits() == key.value.to_bits() {
                return Ok((slot, pos as usize, entry));
            }
        }
        let mut slot = home(key.hash, mask);
        loop {
            // SAFETY: the power-of-two mask bounds each slot. Every occupied slot
            // holds an entry position (possibly the one indexed hole).
            let pos = unsafe { *slots.get_unchecked(slot) };
            if pos == EMPTY {
                return Err(slot);
            }
            let entry = unsafe { entries.get_unchecked(pos as usize) };
            // The indexed hole's UNBOUND key cannot equal a guest key.
            if entry.hash == key.hash && same_key(entry.key, key.value) {
                self.hint.set((slot, pos));
                return Ok((slot, pos as usize, entry));
            }
            slot = (slot + 1) & mask;
        }
    }

    #[inline]
    fn find(&self, key: Key) -> Option<(usize, usize, &Entry)> {
        self.probe(key).ok()
    }

    #[inline]
    pub(super) fn get(&self, key: Key) -> Option<Value> {
        self.find(key).map(|(_, _, entry)| entry.value.get())
    }

    #[inline]
    pub(super) fn has(&self, key: Key) -> bool {
        self.find(key).is_some()
    }

    /// Compare insertion-ordered entries without materializing JS iterators. Probe by
    /// SameValueZero first; distinct object keys can still match structurally. `child`
    /// must not mutate either table or run guest code while entries are borrowed.
    pub(super) fn deep_equal(
        &self, other: &Self, map: bool, mut child: impl FnMut(Value, Value) -> Option<bool>,
    ) -> Option<bool> {
        if self.len() != other.len() {
            return Some(false);
        }
        for entry in self.entries.borrow().iter().filter(|entry| entry.is_live()) {
            let key = Key { value: entry.key, hash: entry.hash };
            let hit = other.get(key);
            if !map && hit.is_some() {
                continue;
            }
            let value = if ops_helpers::is_primitive(entry.key) || symbols::is_symbol_value(entry.key) {
                // Primitive keys are unique under SameValueZero. No other entry can match.
                let Some(value) = hit else { return Some(false) };
                value
            } else if let Some(value) = hit && !value.is_undefined() {
                value
            } else {
                // Bun also searches in insertion order when Map.get returns undefined.
                // An earlier structurally equal key can have a different value.
                let mut found = None;
                for candidate in other.entries.borrow().iter().filter(|entry| entry.is_live()) {
                    if child(entry.key, candidate.key)? {
                        found = Some(candidate.value.get());
                        break;
                    }
                }
                let Some(value) = found else { return Some(false) };
                value
            };
            if map && !child(entry.value.get(), value)? {
                return Some(false);
            }
        }
        Some(true)
    }

    /// Sets `key` to `value`, keeping the position (and original key) of an existing entry.
    pub(super) fn set(&self, rt: &mut Rt, owner: Value, key: Key, value: Value) -> PyResult<()> {
        match self.probe(key) {
            Ok((_, _, entry)) => {
                Self::replace(rt, owner, entry, value);
                Ok(())
            }
            Err(vacant) => self.append(rt, owner, key, value, vacant),
        }
    }

    /// Updates an existing value without allocating; a miss leaves the table unchanged.
    #[inline]
    pub(super) fn set_existing(&self, rt: &Rt, owner: Value, key: Key, value: Value) -> bool {
        let Some((_, _, entry)) = self.find(key) else {
            return false;
        };
        Self::replace(rt, owner, entry, value);
        true
    }

    #[inline]
    fn replace(rt: &Rt, owner: Value, entry: &Entry, value: Value) {
        entry.value.set(value);
        if value.is_heap() {
            barrier(rt, owner);
        }
    }

    fn append(&self, rt: &mut Rt, owner: Value, key: Key, value: Value, mut slot: usize) -> PyResult<()> {
        let live = self.live.get() + 1;
        let mut entries = self.entries.borrow_mut();
        let pos = entries.len();
        let Some(index) = u32::try_from(pos).ok().filter(|&index| index != EMPTY) else {
            drop(entries);
            return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
        };
        let mut slots = self.slots.borrow_mut();
        let reindex = live * 2 > slots.len();
        if reindex {
            Self::reindex(&mut slots, &entries, live);
            self.hole.set(0);
            let mask = slots.len() - 1;
            slot = home(key.hash, mask);
            while slots[slot] != EMPTY {
                slot = (slot + 1) & mask;
            }
        } else if let Some(hole) = self.hole.get().checked_sub(1) {
            // `slot` is the first EMPTY the probe reached. Reuse the hole only if it
            // lies on that probe path, including when the cluster wraps through zero.
            let mask = slots.len() - 1;
            let start = home(key.hash, mask);
            if (hole.wrapping_sub(start) & mask) < (slot.wrapping_sub(start) & mask) {
                slot = hole;
                self.hole.set(0);
            }
        }
        let layout_changed = reindex || pos == entries.capacity();
        let seq = self.next_seq.get();
        self.next_seq.set(seq + 1);
        entries.push(Entry { key: key.value, value: Cell::new(value), hash: key.hash, seq });

        slots[slot] = index;
        self.hint.set((slot, index));
        self.live.set(live);
        drop(slots);
        drop(entries);

        let mut capacity_changed = layout_changed;
        if let Some(index) = self.live_index.borrow_mut().as_mut() {
            index.insert(pos);
            capacity_changed |= pos.is_multiple_of(64);
        }
        if layout_changed {
            self.refresh_trace_layout();
        }
        if key.value.is_heap() || value.is_heap() {
            barrier(rt, owner);
        }
        if capacity_changed {
            native::sync_external::<Self>(rt, &owner);
        }
        Ok(())
    }

    /// Removes `key`; whether it was present.
    pub(super) fn delete(&self, rt: &mut Rt, owner: Value, key: Key) -> bool {
        self.delete_noalloc(key).unwrap_or_else(|pos| {
            self.delete_compacting(rt, owner, pos);
            true
        })
    }

    /// Deletes without allocating, or gives the entry position to delete by compaction.
    #[inline]
    pub(super) fn delete_noalloc(&self, key: Key) -> Result<bool, usize> {
        if let Some(hole) = self.hole.take().checked_sub(1) {
            // The last hole wasn't reused. Close it before finding the next slot, since
            // shifting a probe chain may move the slot that `find` (or its hint) names.
            self.hint.set((0, EMPTY));
            Self::unlink(&mut self.slots.borrow_mut(), &self.entries.borrow(), hole);
        }
        let Some((slot, pos, _)) = self.find(key) else {
            return Ok(false);
        };
        let live = self.live.get() - 1;
        let mut entries = self.entries.borrow_mut();
        if Self::needs_compaction(entries.len(), live) {
            return Err(pos);
        }
        self.remove_entry(&mut entries, slot, pos, live);
        Ok(true)
    }

    const fn needs_compaction(len: usize, live: usize) -> bool {
        let holes = len - live;
        holes >= MIN_COMPACT_HOLES && holes > live
    }

    #[inline]
    fn remove_entry(&self, entries: &mut [Entry], slot: usize, pos: usize, live: usize) {
        self.hint.set((0, EMPTY));
        self.hole.set(slot + 1);
        if let Some(index) = self.live_index.borrow_mut().as_mut() {
            index.remove(pos);
        }
        entries[pos].key = Value::UNBOUND;
        entries[pos].value.set(Value::UNBOUND);
        // An identity probe of the just-deleted key should pass the hole, not exit the
        // trace for a same-hash collision. No probe depends on the hash of a hole.
        entries[pos].hash = !entries[pos].hash;
        // An LRU eviction moves the head past holes before the next live entry.
        // Each hole is passed only once between compactions.
        if self.head.get() == pos {
            let mut head = pos + 1;
            while entries.get(head).is_some_and(|entry| !entry.is_live()) {
                head += 1;
            }
            self.head.set(head);
        }
        self.live.set(live);
    }

    /// Empties the table; cursors continue with entries added afterwards.
    pub(super) fn clear(&self, rt: &mut Rt, owner: Value) {
        *self.entries.borrow_mut() = Vec::new();
        *self.live_index.borrow_mut() = None;
        *self.slots.borrow_mut() = Vec::new();
        self.hole.set(0);
        self.hint.set((0, EMPTY));
        self.live.set(0);
        self.head.set(0);
        self.epoch.set(self.epoch.get() + 1);
        self.refresh_trace_layout();
        native::sync_external::<Self>(rt, &owner);
    }

    /// A cursor before every entry, at the head under the current epoch: what
    /// `Cursor::default()` resolves to on its first step, so that step needs no epoch catch-up.
    pub(super) fn start(&self) -> Cursor {
        Cursor { seq: 0, pos: self.head.get(), epoch: self.epoch.get() }
    }

    /// The step a trace takes: the address of the live entry at `cursor` (its words at
    /// [`TRACE_ENTRY_LAYOUT`]) while the entry positions have not moved since its last step,
    /// advancing it past the entry as [`Self::next`] does. `None`, leaving `cursor` alone, for
    /// a moved table, a hole (the step builds the live index) or the end; [`Self::next`]
    /// decides those.
    pub(super) fn trace_step(&self, cursor: &mut Cursor) -> Option<usize> {
        self.live_step(cursor, |entry| core::ptr::from_ref(entry).addr())
    }

    /// As `trace_step`, but copy the two live values before the table can be mutated.
    pub(super) fn pair_step(&self, cursor: &mut Cursor) -> Option<(Value, Value)> {
        self.live_step(cursor, |entry| (entry.key, entry.value.get()))
    }

    fn live_step<R>(&self, cursor: &mut Cursor, read: impl FnOnce(&Entry) -> R) -> Option<R> {
        if cursor.epoch != self.epoch.get() {
            return None;
        }
        // SAFETY: Table is thread-confined and no mutable borrow is held while a trace runs;
        // the caller reads the entry before anything can mutate the table.
        let entries = unsafe { &*self.entries.as_ptr() };
        // Every entry before the head is a hole, so a live entry at `pos` is past it.
        let entry = entries.get(cursor.pos).filter(|entry| entry.is_live())?;
        cursor.pos += 1;
        cursor.seq = entry.seq + 1;
        Some(read(entry))
    }

    /// Whether [`Self::trace_step`] takes an entry at `cursor` now.
    pub(super) fn trace_steps(&self, cursor: Cursor) -> bool {
        cursor.epoch == self.epoch.get()
            && self.entries.borrow().get(cursor.pos).is_some_and(Entry::is_live)
    }

    /// The next live entry at or after `cursor`, advancing it past the entry.
    pub(super) fn next(&self, rt: &mut Rt, owner: Value, cursor: &mut Cursor) -> Option<(Value, Value)> {
        let mut index_built = false;
        let result = self.advance(cursor, &mut index_built);
        if index_built {
            native::sync_external::<Self>(rt, &owner);
        }
        result
    }

    fn advance(&self, cursor: &mut Cursor, index_built: &mut bool) -> Option<(Value, Value)> {
        let entries = self.entries.borrow();
        let epoch = self.epoch.get();
        let pos = if cursor.epoch == epoch {
            cursor.pos
        } else if cursor.seq == 0 {
            // A fresh cursor: nothing visited yet.
            0
        } else {
            entries.partition_point(|entry| entry.seq < cursor.seq)
        };
        // Every entry before the head is a hole.
        let pos = pos.max(self.head.get());
        cursor.epoch = epoch;
        if let Some(entry) = entries.get(pos) {
            let next = if entry.is_live() {
                Some(pos)
            } else {
                self.live_index
                    .borrow_mut()
                    .get_or_insert_with(|| {
                        *index_built = true;
                        let mut index = LiveIndex::full(entries.len());
                        for (pos, entry) in entries.iter().enumerate() {
                            if !entry.is_live() {
                                index.remove(pos);
                            }
                        }
                        index
                    })
                    .successor(pos)
            };
            if let Some(pos) = next {
                let entry = &entries[pos];
                cursor.pos = pos + 1;
                cursor.seq = entry.seq + 1;
                return Some((entry.key, entry.value.get()));
            }
        }
        cursor.pos = entries.len();
        cursor.seq = self.next_seq.get();
        None
    }

    /// Closes the one indexed hole by backward shift, preserving every live probe path.
    fn unlink(slots: &mut [u32], entries: &[Entry], mut hole: usize) {
        let mask = slots.len() - 1;
        let mut next = (hole + 1) & mask;
        loop {
            let pos = slots[next];
            if pos == EMPTY {
                break;
            }
            // The entry at `next` may fill the hole unless its home lies in (hole, next].
            let from_home = next.wrapping_sub(home(entries[pos as usize].hash, mask)) & mask;
            if from_home >= (next.wrapping_sub(hole) & mask) {
                slots[hole] = pos;
                hole = next;
            }
            next = (next + 1) & mask;
        }
        slots[hole] = EMPTY;
    }

    /// Drops the holes, moving entry positions (cursors re-find theirs by sequence number).
    #[cold]
    fn delete_compacting(&self, rt: &mut Rt, owner: Value, pos: usize) {
        *self.live_index.borrow_mut() = None;
        let live = self.live.get() - 1;
        {
            let mut entries = self.entries.borrow_mut();
            // Reindexing below replaces the whole slot table, so no backward shift is needed.
            entries[pos].key = Value::UNBOUND;
            entries.retain(Entry::is_live);
            // A table that deletes as fast as it appends (an LRU cache) refills the same
            // capacity before its next compaction: only a much smaller table gives memory back.
            let wanted = (live * 2).max(8);
            if entries.capacity() > wanted * 4 {
                entries.shrink_to(wanted);
            }
            Self::reindex(&mut self.slots.borrow_mut(), &entries, live);
        }
        self.live.set(live);
        self.head.set(0);
        self.epoch.set(self.epoch.get() + 1);
        self.hint.set((0, EMPTY));
        self.hole.set(0);
        self.refresh_trace_layout();
        native::sync_external::<Self>(rt, &owner);
    }

    /// Rebuilds the index with room for `count` live entries at most half full.
    fn reindex(slots: &mut Vec<u32>, entries: &[Entry], count: usize) {
        let size = (count * 2).max(8).next_power_of_two();
        let mask = size - 1;
        // A compaction keeps the size: reuse the allocation.
        if slots.len() == size {
            slots.fill(EMPTY);
        } else {
            *slots = vec![EMPTY; size];
        }
        for (pos, entry) in entries.iter().enumerate().filter(|(_, entry)| entry.is_live()) {
            let mut slot = home(entry.hash, mask);
            while slots[slot] != EMPTY {
                slot = (slot + 1) & mask;
            }
            slots[slot] = pos as u32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Cell, Cursor, Entry, Key, LiveIndex, Table, Value};

    #[test]
    fn deleted_slot_reuse_preserves_wrapping_collisions_and_iteration() {
        let mut vm = crate::Interpreter::new(Default::default()).expect("interpreter");
        let rt = &mut vm.main_context_mut().rt;
        let ty = super::super::private_type(rt, &super::super::TABLE_TYPE).expect("table type");
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, super::native::alloc(rt, ty, Table::default()).expect("table"));
            let owner = roots[0];
            let table = super::of(&owner);
            // Force three distinct keys with the same full hash through slots 7, 0, 1.
            let key = |n, hash| Key { value: Value::int(n).unwrap(), hash };
            let (a, b, c) = (key(1, 7), key(2, 7), key(3, 7));
            for k in [a, b, c] {
                table.set(rt, owner, k, k.value).unwrap();
            }
            let mut cursor = table.start();
            let next = |rt: &mut super::Rt, cursor: &mut Cursor| {
                table.next(rt, owner, cursor).map(|(key, _)| key)
            };
            assert_eq!(next(rt, &mut cursor), Some(a.value));
            assert!(table.delete(rt, owner, b));
            // A same-hash live key beyond the hole must update in place, not duplicate.
            table.set(rt, owner, c, Value::TRUE).unwrap();
            assert_eq!(table.len(), 2);
            table.set(rt, owner, b, Value::FALSE).unwrap();
            assert_eq!(table.hole.get(), 0);
            assert_eq!(next(rt, &mut cursor), Some(c.value));
            assert_eq!(next(rt, &mut cursor), Some(b.value));
            assert_eq!(next(rt, &mut cursor), None);

            assert!(table.delete(rt, owner, a));
            let other = key(4, 4);
            table.set(rt, owner, other, other.value).unwrap();
            // This insert probed a disjoint run. Closing the old hole on the next
            // deletion moves c's slot, even if a preceding get has cached it.
            assert_eq!(table.get(c), Some(Value::TRUE));
            assert!(table.delete(rt, owner, c));
            assert_eq!(table.get(b), Some(Value::FALSE));
            assert!(table.has(other));
            assert!(!table.has(a) && !table.has(c));

            // Grow with that hole still outstanding. The new index contains only live
            // positions and must not subsequently reuse a slot from the old index.
            for k in [key(5, 2), key(6, 3), key(7, 7)] {
                table.set(rt, owner, k, k.value).unwrap();
            }
            assert_eq!(table.hole.get(), 0);
            assert_eq!(table.len(), 5);
            assert_eq!(table.get(b), Some(Value::FALSE));
        });
    }

    #[test]
    fn cursor_builds_the_index_only_when_it_encounters_a_hole() {
        let table = Table::default();
        table.entries.borrow_mut().extend(
            [Value::TRUE, Value::UNBOUND, Value::FALSE]
                .into_iter()
                .enumerate()
                .map(|(seq, key)| Entry { key, value: Cell::new(key), hash: 0, seq: seq as u64 }),
        );
        let mut cursor = Cursor::default();
        let mut built = false;
        assert_eq!(table.advance(&mut cursor, &mut built), Some((Value::TRUE, Value::TRUE)));
        assert!(!built);
        assert!(table.live_index.borrow().is_none());
        assert_eq!(table.advance(&mut cursor, &mut built), Some((Value::FALSE, Value::FALSE)));
        assert!(built);
        assert!(table.advance(&mut cursor, &mut built).is_none());
    }

    #[test]
    fn successors_survive_empty_words_and_root_growth() {
        let mut index = LiveIndex::full(4096);
        for pos in 1..4096 {
            index.remove(pos);
        }
        index.insert(4096);
        assert_eq!(index.successor(0), Some(0));
        assert_eq!(index.successor(1), Some(4096));
        index.remove(0);
        assert_eq!(index.successor(0), Some(4096));
        assert_eq!(index.successor(4097), None);
    }
}

/// The write barrier after storing a key or value into the table `owner`.
fn barrier(rt: &Rt, owner: Value) {
    if let Some(object) = object_of(owner) {
        rt.barrier_object(object);
    }
}
