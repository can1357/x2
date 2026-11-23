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
//! deletes as fast as it appends.

use std::cell::{Cell, RefCell};
use std::mem::{offset_of, size_of};

use abi::Value;
use gc::Tracer;
use objects::compare::RichOp;
use objects::native::{self, NativeObject};
use objects::string::{self, Str};
use objects::{ErrArg, Exc, Gc, PyResult, Rt, int, numeric, object_of};

use super::super::{bigint, number_value};

/// An index slot holding no entry.
pub(super) const EMPTY: u32 = u32::MAX;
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
    version: u64,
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
    /// Linear-probing index of the live entries' positions; a power of two, at most half
    /// full, or empty.
    slots: RefCell<Vec<u32>>,
    /// Built only for tables with holes, then discarded by compaction.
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
            version: self.trace_layout.get().version.wrapping_add(1),
            mask: slots.len().saturating_sub(1),
            slots: slots.as_ptr(),
            entries: self.entries.borrow().as_ptr(),
        });
    }

    /// The observed buffer version and offsets from the native storage object's header.
    pub(super) fn trace_layout(&self, storage: Value) -> (i64, [i64; 4]) {
        let base = (self.trace_layout.as_ptr().addr() - storage.addr()) as i64;
        (self.trace_layout.get().version as i64, [
            base + offset_of!(TraceLayout, version) as i64,
            base + offset_of!(TraceLayout, mask) as i64,
            base + offset_of!(TraceLayout, slots) as i64,
            base + offset_of!(TraceLayout, entries) as i64,
        ])
    }

    /// Number of unequal hashes before a bit-identical hit or an empty bucket. A long
    /// probe or same-hash collision that would need content equality keeps the helper.
    pub(super) fn trace_buckets(&self, key: Key) -> Option<(u8, bool)> {
        let slots = self.slots.borrow();
        let mask = slots.len().checked_sub(1)?;
        let entries = self.entries.borrow();
        let mut slot = home(key.hash, mask);
        for skipped in 0..=3 {
            let pos = slots[slot];
            if pos == EMPTY {
                return Some((skipped, false));
            }
            let entry = &entries[pos as usize];
            if entry.hash == key.hash {
                return (entry.key == key.value).then_some((skipped, true));
            }
            slot = (slot + 1) & mask;
        }
        None
    }

    /// Number of live entries.
    pub(super) fn len(&self) -> usize {
        self.live.get()
    }

    /// The index slot and entry position of `key`.
    #[inline]
    fn find(&self, key: Key) -> Option<(usize, usize, &Entry)> {
        // SAFETY: Table is thread-confined. No caller holds a mutable borrow of either
        // buffer on entry, and comparison neither allocates nor reenters the runtime.
        // Callers consume the entry before mutating either buffer; only its value Cell
        // may be written through the returned reference.
        let (slots, entries) = unsafe { (&*self.slots.as_ptr(), &*self.entries.as_ptr()) };
        let mask = slots.len().checked_sub(1)?;
        let (slot, pos) = self.hint.get();
        if pos != EMPTY {
            // SAFETY: a nonempty table's hint is either cleared or names a live entry.
            let entry = unsafe { entries.get_unchecked(pos as usize) };
            if entry.key.to_bits() == key.value.to_bits() {
                return Some((slot, pos as usize, entry));
            }
        }
        let mut slot = home(key.hash, mask);
        loop {
            // SAFETY: the power-of-two mask bounds each slot. Every occupied slot
            // holds the position of a live entry.
            let pos = unsafe { *slots.get_unchecked(slot) };
            if pos == EMPTY {
                return None;
            }
            let entry = unsafe { entries.get_unchecked(pos as usize) };
            if entry.hash == key.hash && same_key(entry.key, key.value) {
                self.hint.set((slot, pos));
                return Some((slot, pos as usize, entry));
            }
            slot = (slot + 1) & mask;
        }
    }

    #[inline]
    pub(super) fn get(&self, key: Key) -> Option<Value> {
        self.find(key).map(|(_, _, entry)| entry.value.get())
    }

    #[inline]
    pub(super) fn has(&self, key: Key) -> bool {
        self.find(key).is_some()
    }

    /// Sets `key` to `value`, keeping the position (and original key) of an existing entry.
    pub(super) fn set(&self, rt: &mut Rt, owner: Value, key: Key, value: Value) -> PyResult<()> {
        if self.set_existing(rt, owner, key, value) {
            Ok(())
        } else {
            self.append(rt, owner, key, value)
        }
    }

    /// Updates an existing value without allocating; a miss leaves the table unchanged.
    #[inline]
    pub(super) fn set_existing(&self, rt: &Rt, owner: Value, key: Key, value: Value) -> bool {
        let Some((_, _, entry)) = self.find(key) else {
            return false;
        };
        entry.value.set(value);
        if value.is_heap() {
            barrier(rt, owner);
        }
        true
    }

    #[cold]
    fn append(&self, rt: &mut Rt, owner: Value, key: Key, value: Value) -> PyResult<()> {
        let live = self.live.get();
        // `delete` compacts when holes cross the threshold. Appending can only lower
        // their fraction, so it never needs to check compaction again.
        let (pos, mut layout_changed) = {
            let entries = self.entries.borrow();
            (entries.len(), entries.len() == entries.capacity())
        };
        let Some(index) = u32::try_from(pos).ok().filter(|&index| index != EMPTY) else {
            return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
        };
        if (live + 1) * 2 > self.slots.borrow().len() {
            self.reindex(live + 1);
            layout_changed = true;
        }
        let seq = self.next_seq.get();
        self.next_seq.set(seq + 1);
        self.entries.borrow_mut().push(Entry { key: key.value, value: Cell::new(value), hash: key.hash, seq });
        let mut capacity_changed = layout_changed;
        if let Some(index) = self.live_index.borrow_mut().as_mut() {
            index.insert(pos);
            capacity_changed |= pos.is_multiple_of(64);
        }
        {
            let mut slots = self.slots.borrow_mut();
            let mask = slots.len() - 1;
            let mut slot = home(key.hash, mask);
            while slots[slot] != EMPTY {
                slot = (slot + 1) & mask;
            }
            slots[slot] = index;
            self.hint.set((slot, index));
        }
        self.live.set(live + 1);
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
        let Some((slot, pos, _)) = self.find(key) else {
            return false;
        };
        let live = self.live.get() - 1;
        let len;
        let mut capacity_changed;
        {
            let mut entries = self.entries.borrow_mut();
            len = entries.len();
            let mut index = self.live_index.borrow_mut();
            capacity_changed = index.is_none();
            let index = index.get_or_insert_with(|| LiveIndex::full(len));
            self.remove_entry(&mut entries, index, slot, pos, live);
        }
        if Self::needs_compaction(len, live) {
            self.compact();
            capacity_changed = true;
        }
        if capacity_changed {
            native::sync_external::<Self>(rt, &owner);
        }
        true
    }

    /// Deletes without allocating, or declines before mutation if a slow path is needed.
    #[inline]
    pub(super) fn delete_existing_noalloc(&self, key: Key) -> Option<bool> {
        let Some((slot, pos, _)) = self.find(key) else {
            return Some(false);
        };
        let live = self.live.get() - 1;
        let mut entries = self.entries.borrow_mut();
        if Self::needs_compaction(entries.len(), live) {
            return None;
        }
        let mut index = self.live_index.borrow_mut();
        self.remove_entry(&mut entries, index.as_mut()?, slot, pos, live);
        Some(true)
    }

    const fn needs_compaction(len: usize, live: usize) -> bool {
        let holes = len - live;
        holes >= MIN_COMPACT_HOLES && holes > live
    }

    fn remove_entry(&self, entries: &mut [Entry], index: &mut LiveIndex, slot: usize, pos: usize, live: usize) {
        self.hint.set((0, EMPTY));
        self.unlink(entries, slot);
        index.remove(pos);
        entries[pos].key = Value::UNBOUND;
        entries[pos].value.set(Value::UNBOUND);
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
        self.hint.set((0, EMPTY));
        self.live.set(0);
        self.head.set(0);
        self.epoch.set(self.epoch.get() + 1);
        self.refresh_trace_layout();
        native::sync_external::<Self>(rt, &owner);
    }

    /// The next live entry at or after `cursor`, advancing it past the entry.
    pub(super) fn next(&self, cursor: &mut Cursor) -> Option<(Value, Value)> {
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
                self.live_index.borrow().as_ref().and_then(|index| index.successor(pos))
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

    /// Clears index slot `hole` by backward-shift deletion, so probes need no tombstones.
    fn unlink(&self, entries: &[Entry], mut hole: usize) {
        let mut slots = self.slots.borrow_mut();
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
    fn compact(&self) {
        *self.live_index.borrow_mut() = None;
        {
            let mut entries = self.entries.borrow_mut();
            entries.retain(Entry::is_live);
            // A table that deletes as fast as it appends (an LRU cache) refills the same
            // capacity before its next compaction: only a much smaller table gives memory back.
            let wanted = (entries.len() * 2).max(8);
            if entries.capacity() > wanted * 4 {
                entries.shrink_to(wanted);
            }
        }
        self.head.set(0);
        self.epoch.set(self.epoch.get() + 1);
        self.reindex(self.live.get());
        self.refresh_trace_layout();
    }

    /// Rebuilds the index with room for `count` live entries at most half full.
    fn reindex(&self, count: usize) {
        self.hint.set((0, EMPTY));
        let entries = self.entries.borrow();
        let size = (count * 2).max(8).next_power_of_two();
        let mask = size - 1;
        let mut slots = self.slots.borrow_mut();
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
    use super::LiveIndex;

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
