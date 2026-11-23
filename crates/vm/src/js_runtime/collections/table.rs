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

use std::cell::{Cell, RefCell};
use std::mem::size_of;

use abi::Value;
use gc::Tracer;
use objects::compare::RichOp;
use objects::native::{self, NativeObject};
use objects::string::{self, Str};
use objects::{ErrArg, Exc, Gc, PyResult, Rt, int, numeric, object_of};

use super::super::{bigint, number_value};

/// An index slot holding no entry.
const EMPTY: u32 = u32::MAX;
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
    pub(super) fn fast(rt: &Rt, value: Value) -> Option<Self> {
        let value = if value.is_float() {
            normalize_number(value.as_f64())
        } else if value.is_bigint() {
            // `as` rounds to nearest, ties to even, as the full conversion does.
            normalize_number(int::small(value)? as f64)
        } else {
            value
        };
        Some(Self::hashed(rt, value))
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
        let mixed = raw.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        Self { value, hash: mixed ^ (mixed >> 29) }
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
    match (bigint::integer(a), bigint::integer(b)) {
        (Some(x), Some(y)) => numeric::compare(x, y, RichOp::Eq),
        _ => false,
    }
}

#[derive(Clone, Copy)]
struct Entry {
    /// `Value::UNBOUND` for a deleted entry.
    key: Value,
    value: Value,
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

/// The storage of one `Map` or `Set`.
#[derive(Default)]
pub(super) struct Table {
    /// Entries in insertion order, deleted ones as holes.
    entries: RefCell<Vec<Entry>>,
    /// Linear-probing index of the live entries' positions; a power of two, at most half
    /// full, or empty.
    slots: RefCell<Vec<u32>>,
    live: Cell<usize>,
    next_seq: Cell<u64>,
    /// Counts the times entry positions moved (compaction, `clear`).
    epoch: Cell<u64>,
}

// SAFETY: `trace` reports every key and value of the entries; every store of a key or value
// runs the owner's barrier; dropping frees only Rust memory, and no GC allocation or Python
// call happens while a `RefCell` borrow is held.
unsafe impl NativeObject for Table {
    fn trace(&self, tracer: &mut Tracer) {
        for entry in self.entries.borrow().iter().filter(|entry| entry.is_live()) {
            tracer.value(entry.key);
            tracer.value(entry.value);
        }
    }

    fn external_bytes(&self) -> usize {
        self.entries.borrow().capacity() * size_of::<Entry>()
            + self.slots.borrow().capacity() * size_of::<u32>()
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
    /// Number of live entries.
    pub(super) fn len(&self) -> usize {
        self.live.get()
    }

    /// The index slot and entry position of `key`.
    fn find(&self, key: Key) -> Option<(usize, usize)> {
        let slots = self.slots.borrow();
        if slots.is_empty() {
            return None;
        }
        let entries = self.entries.borrow();
        let mask = slots.len() - 1;
        let mut slot = home(key.hash, mask);
        loop {
            let pos = slots[slot];
            if pos == EMPTY {
                return None;
            }
            let entry = &entries[pos as usize];
            if entry.hash == key.hash && same_key(entry.key, key.value) {
                return Some((slot, pos as usize));
            }
            slot = (slot + 1) & mask;
        }
    }

    pub(super) fn get(&self, key: Key) -> Option<Value> {
        self.find(key).map(|(_, pos)| self.entries.borrow()[pos].value)
    }

    pub(super) fn has(&self, key: Key) -> bool {
        self.find(key).is_some()
    }

    /// Sets `key` to `value`, keeping the position (and original key) of an existing entry.
    pub(super) fn set(&self, rt: &mut Rt, owner: Value, key: Key, value: Value) -> PyResult<()> {
        if let Some((_, pos)) = self.find(key) {
            self.entries.borrow_mut()[pos].value = value;
        } else {
            self.append(rt, owner, key, value)?;
        }
        barrier(rt, owner);
        Ok(())
    }

    fn append(&self, rt: &mut Rt, owner: Value, key: Key, value: Value) -> PyResult<()> {
        let live = self.live.get();
        let len = self.entries.borrow().len();
        if len - live >= MIN_COMPACT_HOLES && len - live > len / 2 {
            self.compact();
        }
        let pos = self.entries.borrow().len();
        let Some(index) = u32::try_from(pos).ok().filter(|&index| index != EMPTY) else {
            return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
        };
        if (live + 1) * 2 > self.slots.borrow().len() {
            self.reindex(live + 1);
        }
        let seq = self.next_seq.get();
        self.next_seq.set(seq + 1);
        self.entries.borrow_mut().push(Entry { key: key.value, value, hash: key.hash, seq });
        {
            let mut slots = self.slots.borrow_mut();
            let mask = slots.len() - 1;
            let mut slot = home(key.hash, mask);
            while slots[slot] != EMPTY {
                slot = (slot + 1) & mask;
            }
            slots[slot] = index;
        }
        self.live.set(live + 1);
        native::sync_external::<Self>(rt, &owner);
        Ok(())
    }

    /// Removes `key`; whether it was present.
    pub(super) fn delete(&self, rt: &mut Rt, owner: Value, key: Key) -> bool {
        let Some((slot, pos)) = self.find(key) else {
            return false;
        };
        {
            let mut entries = self.entries.borrow_mut();
            self.unlink(&entries, slot);
            let entry = &mut entries[pos];
            entry.key = Value::UNBOUND;
            entry.value = Value::UNBOUND;
        }
        let live = self.live.get() - 1;
        self.live.set(live);
        let len = self.entries.borrow().len();
        if len - live >= MIN_COMPACT_HOLES && len - live > live {
            self.compact();
            native::sync_external::<Self>(rt, &owner);
        }
        true
    }

    /// Empties the table; cursors continue with entries added afterwards.
    pub(super) fn clear(&self, rt: &mut Rt, owner: Value) {
        *self.entries.borrow_mut() = Vec::new();
        *self.slots.borrow_mut() = Vec::new();
        self.live.set(0);
        self.epoch.set(self.epoch.get() + 1);
        native::sync_external::<Self>(rt, &owner);
    }

    /// The next live entry at or after `cursor`, advancing it past the entry.
    pub(super) fn next(&self, cursor: &mut Cursor) -> Option<(Value, Value)> {
        let entries = self.entries.borrow();
        let epoch = self.epoch.get();
        let mut pos = if cursor.epoch == epoch {
            cursor.pos
        } else {
            entries.partition_point(|entry| entry.seq < cursor.seq)
        };
        cursor.epoch = epoch;
        while let Some(entry) = entries.get(pos) {
            pos += 1;
            if entry.is_live() {
                cursor.pos = pos;
                cursor.seq = entry.seq + 1;
                return Some((entry.key, entry.value));
            }
        }
        cursor.pos = pos;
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
        {
            let mut entries = self.entries.borrow_mut();
            entries.retain(Entry::is_live);
            let wanted = entries.len() * 2;
            entries.shrink_to(wanted);
        }
        self.epoch.set(self.epoch.get() + 1);
        self.reindex(self.live.get());
    }

    /// Rebuilds the index with room for `count` live entries at most half full.
    fn reindex(&self, count: usize) {
        let entries = self.entries.borrow();
        let size = (count * 2).max(8).next_power_of_two();
        let mask = size - 1;
        let mut slots = vec![EMPTY; size];
        for (pos, entry) in entries.iter().enumerate().filter(|(_, entry)| entry.is_live()) {
            let mut slot = home(entry.hash, mask);
            while slots[slot] != EMPTY {
                slot = (slot + 1) & mask;
            }
            slots[slot] = pos as u32;
        }
        *self.slots.borrow_mut() = slots;
    }
}

/// The write barrier after storing a key or value into the table `owner`.
fn barrier(rt: &Rt, owner: Value) {
    if let Some(object) = object_of(owner) {
        rt.barrier_object(object);
    }
}
