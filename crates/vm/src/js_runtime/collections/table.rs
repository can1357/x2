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
//! compacts, except that the newest entry, once its bucket is cleared, is dropped. Each
//! entry carries an increasing sequence number, so a [`Cursor`] that saw compaction, such a
//! drop or `clear` resumes at the first entry at or after its next sequence number: entries
//! added during iteration are visited, deleted ones are not.
//!
//! Remember the last query, even if it matched a distinct equal string or BigInt. Repeating
//! that query reuses the slot; deleting it leaves the slot ready for reinsertion. A head
//! position bounds the leading holes an LRU eviction leaves, so a fresh iterator starts at the
//! first live entry, and compaction keeps the entry and index allocations of a table that
//! deletes as fast as it appends. A deletion shifts the rest of its key's probe run back
//! (backward-shift deletion), so no bucket names a deleted entry, the index stays at most
//! a quarter full ([`INDEX_SPREAD`]), and deleting a key and adding it again (an LRU's move to the back) needs
//! neither a rebuilt index nor a longer probe.

use std::cell::{Cell, RefCell};
use std::mem::{MaybeUninit, offset_of, size_of};
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;

use abi::Value;
use gc::Tracer;
use objects::compare::RichOp;
use objects::int::BigInt;
use objects::native::{self, NativeObject};
use objects::string::{self, Str};
use objects::{ErrArg, Exc, Gc, PyResult, Rt, int, numeric, object_of};

use super::super::{bigint, ops_helpers, symbols};

/// An index slot holding no entry.
pub(super) const EMPTY: u32 = u32::MAX;
pub(super) const HASH_MULTIPLIER: i64 = 0x9e37_79b9_7f4a_7c15_u64 as i64;
/// Right shift folding high product bits into the low index bits. 43 brings the active
/// exponent/mantissa bits of IEEE-754 floats (whose low 40+ bits are often zero) and aligned
/// heap pointers down to bit 0 while keeping 21 folded bits for large power-of-two tables.
pub(super) const HASH_SHIFT: i64 = 43;
/// XORed into a `BigInt` key's unmixed hash: small n and n BigInt are never the same key,
/// so their hashes stay apart even when their integer payloads coincide.
pub(super) const BIGINT_HASH_DOMAIN: u64 = Value::TAGGED_MIN;
/// Holes tolerated before a removal compacts the entries.
const MIN_COMPACT_HOLES: usize = 16;
/// Index buckets per live entry, at least: an index at most a quarter full ends most misses
/// (a `has` before an insertion, every eviction's `unindex`) at the first or second bucket,
/// where denser runs make the probe loop's exit unpredictable.
const INDEX_SPREAD: usize = 4;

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
        let normalized = if value.is_int() { value } else { Self::normalize_fast(value)? };
        Some(Self::hashed(rt, normalized))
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

    /// [`Key::fast`] where it calls nothing: an immediate (a float normalized in place), a
    /// string whose hash is cached, a JS `BigInt`, or another heap value that is no integer.
    /// `None` for the rest (a Python integer object to normalize, a string to hash).
    #[inline(always)]
    pub(super) fn leaf(value: Value) -> Option<Self> {
        if value.is_int() {
            return Some(Self::mix(value, value.as_int() as u64));
        }
        if let Some(text) = Gc::<Str>::exact(value) {
            return match string::cached_hash(text) {
                Some(hash) => Some(Self { value, hash: hash as u64 }),
                None => None,
            };
        }
        if value.is_float() {
            return Some(Self::float(value.as_f64()));
        }
        if value.is_bigint() {
            return None;
        }
        if let Some(object) = int::js_object(value) {
            return Some(Self::js_bigint_leaf(value, object));
        }
        Some(Self::mix(value, value.to_bits()))
    }

    /// [`Self::js_bigint`] out of the interpreter's inlined leaves.
    #[inline(never)]
    fn js_bigint_leaf(value: Value, object: Gc<BigInt>) -> Self {
        Self::js_bigint(value, object)
    }

    /// The key of the JS `BigInt` `value` (`object`), hashed by its value: `SameValueZero`
    /// compares `BigInt`s by value. Pure arithmetic on the digits.
    #[inline]
    fn js_bigint(value: Value, object: Gc<BigInt>) -> Self {
        // A value that fits `i128` is always stored inline, so an inline and a wide BigInt are
        // never equal and each may hash its own way: an inline one by its two words.
        let raw = match object.inline() {
            Some(wide) => (wide as u64).wrapping_add(((wide >> 64) as u64).wrapping_mul(HASH_MULTIPLIER as u64)),
            None => int::hash(value) as u64,
        };
        Self::mix(value, raw ^ BIGINT_HASH_DOMAIN)
    }

    /// The key of the number `number`, kept out of the interpreter's inlined leaves.
    #[inline(never)]
    fn float(number: f64) -> Self {
        let normalized = normalize_number(number);
        let raw = if normalized.is_int() { normalized.as_int() as u64 } else { normalized.to_bits() };
        Self::mix(normalized, raw)
    }

    /// A normalized key with its hash.
    #[inline]
    fn hashed(rt: &Rt, value: Value) -> Self {
        if value.is_int() {
            return Self::mix(value, value.as_int() as u64);
        }
        if !value.is_heap() {
            // No string and no `BigInt`: an immediate is its own key.
            return Self::mix(value, value.to_bits());
        }
        if let Some(text) = Gc::<Str>::exact(value) {
            // The runtime's salted content hash is already distributed.
            return Self { value, hash: string::hash(rt, text) as u64 };
        }
        if let Some(object) = int::js_object(value) {
            return Self::js_bigint(value, object);
        }
        Self::mix(value, value.to_bits())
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

/// The `SameValueZero` form of a number: `number_value`'s, with `-0` as `+0` and every NaN
/// the canonical one. The integral test is a conversion round trip, not `fract` (a libm
/// call on x86-64).
#[inline(always)]
fn normalize_number(number: f64) -> Value {
    // `as` saturates and turns NaN into 0, so the round trip holds exactly for integral
    // values, `-0` included (it compares equal to `0`). Every immediate int is its own key
    // (`Key::fast` keeps it), so every integral float in the immediate range is that int,
    // as a trace's guarded `CONV flt→int` makes it.
    let int = number as i64;
    if int as f64 == number
        && let Some(value) = Value::int(int)
    {
        return value;
    }
    // What `number_value` makes of the rest: the float itself.
    Value::from_f64(if number.is_nan() { f64::NAN } else { number })
}

/// [`same_key`] of two distinct keys with equal hashes, the second a [`Key::leaf`] heap key,
/// where it calls nothing: two strings short enough for [`string::eq_short`] or two JS
/// `BigInt`s by value; `None` for longer strings. Out of the interpreter's inlined leaves,
/// which reach it for equal strings and `BigInt`s and full-hash collisions only.
#[inline(never)]
fn same_leaf_key(stored: Value, query: Value) -> Option<bool> {
    if let Some(text) = Gc::<Str>::exact(query) {
        return match Gc::<Str>::exact(stored) {
            Some(stored) => string::eq_short(text, stored),
            None => Some(false),
        };
    }
    Some(int::js_object(query).is_some() && same_key(stored, query))
}

/// SameValueZero on distinct normalized heap keys whose hashes already matched.
fn same_heap_key(a: Value, b: Value) -> bool {
    if let (Some(x), Some(y)) = (Gc::<Str>::exact(a), Gc::<Str>::exact(b)) {
        return match (string::narrow_units(&x), string::narrow_units(&y)) {
            (Some(a), Some(b)) => a == b,
            (None, None) => string::eq(x, y),
            _ => false,
        };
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

/// SameValueZero on normalized keys.
#[inline]
fn same_key(a: Value, b: Value) -> bool {
    a.to_bits() == b.to_bits() || (b.is_heap() && same_heap_key(a, b))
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

impl Cursor {
    /// The cursor's `(position, sequence number, epoch)`, as an iterator object stores them.
    pub(in crate::js_runtime) const fn parts(self) -> (usize, u64, u64) {
        (self.pos, self.seq, self.epoch)
    }

    /// The cursor with these [`Self::parts`].
    pub(in crate::js_runtime) const fn from_parts(pos: usize, seq: u64, epoch: u64) -> Self {
        Self { seq, pos, epoch }
    }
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

/// Offset of the sequence number word (`u64`) in an entry ([`TRACE_ENTRY_LAYOUT`]'s
/// address): a step past the entry sets its cursor's sequence number to one more.
pub(super) const TRACE_ENTRY_SEQ_OFFSET: i64 = offset_of!(Entry, seq) as i64;

/// Entries a table holds inline, with the index that keeps them a quarter full: a small
/// `Map` or `Set` never calls the system allocator.
const INLINE_ENTRIES: usize = 4;
const INLINE_SLOTS: usize = INLINE_ENTRIES * INDEX_SPREAD;
type Entries = Buf<Entry, INLINE_ENTRIES>;
type Slots = Buf<u32, INLINE_SLOTS>;

/// A growable buffer of elements without drop glue whose first `N` live in the buffer
/// itself. Reads cost what a `Vec`'s do: `ptr` is the address of element 0 wherever the
/// elements are.
///
/// **Invariant.** `ptr` points into `inline` while the capacity is `N`, so a buffer with a
/// capacity must not move. A table gets its first capacity after it was allocated on the
/// heap, which never moves it; compiled code keeps the same addresses ([`TraceLayout`]).
#[repr(C)]
struct Buf<T, const N: usize> {
    ptr: NonNull<T>,
    len: usize,
    cap: usize,
    /// The allocation of a capacity above `N`, all of it as its length.
    spilled: Vec<MaybeUninit<T>>,
    inline: [MaybeUninit<T>; N],
}

impl<T, const N: usize> Default for Buf<T, N> {
    fn default() -> Self {
        const { assert!(!std::mem::needs_drop::<T>()) };
        Self { ptr: NonNull::dangling(), len: 0, cap: 0, spilled: Vec::new(), inline: [const { MaybeUninit::uninit() }; N] }
    }
}

impl<T, const N: usize> Deref for Buf<T, N> {
    type Target = [T];

    #[inline(always)]
    fn deref(&self) -> &[T] {
        // SAFETY: the first `len` elements at `ptr` are initialized (a dangling `ptr` has none).
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl<T, const N: usize> DerefMut for Buf<T, N> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut [T] {
        // SAFETY: as in `deref`, through the unique reference.
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl<T, const N: usize> Buf<T, N> {
    const fn capacity(&self) -> usize {
        self.cap
    }

    /// Bytes this buffer holds outside the table.
    fn heap_bytes(&self) -> usize {
        self.spilled.capacity() * size_of::<T>()
    }

    /// Moves the elements to a capacity of at least `cap` and `len`: inline up to `N`, in
    /// an allocation that grows and shrinks in place where the allocator can above it.
    fn set_capacity(&mut self, cap: usize) {
        let cap = cap.max(self.len).max(N);
        if cap == self.cap {
            return;
        }
        if cap == N {
            // SAFETY: at most `N` elements move from the allocation to the inline array.
            unsafe { core::ptr::copy_nonoverlapping(self.ptr.as_ptr(), self.inline.as_mut_ptr().cast::<T>(), self.len) };
            self.spilled = Vec::new();
            self.ptr = NonNull::from(&mut self.inline).cast();
            self.cap = N;
            return;
        }
        if self.cap <= N {
            let mut spilled = Vec::<MaybeUninit<T>>::with_capacity(cap);
            // SAFETY: uninitialized elements need no initialization, and the `len` inline
            // elements fit the new allocation.
            unsafe {
                spilled.set_len(spilled.capacity());
                core::ptr::copy_nonoverlapping(self.ptr.as_ptr(), spilled.as_mut_ptr().cast::<T>(), self.len);
            }
            self.spilled = spilled;
        } else if cap > self.cap {
            self.spilled.reserve_exact(cap - self.cap);
            // SAFETY: as above.
            unsafe { self.spilled.set_len(self.spilled.capacity()) };
        } else {
            self.spilled.truncate(cap);
            self.spilled.shrink_to_fit();
        }
        // SAFETY: the allocation's address.
        self.ptr = unsafe { NonNull::new_unchecked(self.spilled.as_mut_ptr().cast::<T>()) };
        self.cap = self.spilled.len();
    }

    #[inline(always)]
    fn push(&mut self, value: T) {
        if self.len == self.cap {
            self.set_capacity(self.cap * 2);
        }
        // SAFETY: `len` is inside the capacity.
        unsafe { self.ptr.as_ptr().add(self.len).write(value) };
        self.len += 1;
    }

    /// Drops the last element of a non-empty buffer.
    #[inline(always)]
    fn pop(&mut self) {
        self.len -= 1;
    }

    /// Keeps the elements `keep` accepts, in order.
    fn retain(&mut self, keep: impl Fn(&T) -> bool) {
        let (base, len) = (self.ptr.as_ptr(), self.len);
        let mut kept = 0;
        // SAFETY: every index is below `len`; an element moves down past dropped ones only,
        // to a different address.
        unsafe {
            while kept < len && keep(&*base.add(kept)) {
                kept += 1;
            }
            for index in kept + 1..len {
                if keep(&*base.add(index)) {
                    core::ptr::copy_nonoverlapping(base.add(index), base.add(kept), 1);
                    kept += 1;
                }
            }
        }
        self.len = kept;
    }

    /// Empties the buffer and gives its allocation back; the inline capacity stays.
    fn reset(&mut self) {
        self.len = 0;
        if self.cap > N {
            self.spilled = Vec::new();
            self.ptr = NonNull::dangling();
            self.cap = 0;
        }
    }
}

impl<T: Copy, const N: usize> Buf<T, N> {
    /// Makes the buffer `len` copies of `value`, dropping its elements; a buffer of that
    /// capacity keeps its allocation.
    fn refill(&mut self, value: T, len: usize) {
        if len.max(N) != self.cap {
            self.reset();
            self.set_capacity(len);
        }
        // SAFETY: `len` is inside the capacity, and uninitialized elements are written as such.
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr().cast::<MaybeUninit<T>>(), len) }
            .fill(MaybeUninit::new(value));
        self.len = len;
    }
}

/// A probe result for one normalized query. A heap query need not be the stored key
/// (and no deleted entry roots a key): its bits are comparable only in the same GC
/// epoch, as in the compact dict's shape-index cache. Never trace or dereference them.
#[derive(Clone, Copy)]
struct Hint {
    bits: u64,
    epoch: u64,
    slot: usize,
    /// `EMPTY` means a known vacancy: the empty bucket that ends the query's probe.
    pos: u32,
}

impl Default for Hint {
    fn default() -> Self {
        Self { bits: Value::UNBOUND.to_bits(), epoch: 0, slot: 0, pos: EMPTY }
    }
}

/// The storage of one `Map` or `Set`. The words compiled code reads come first, at the
/// small offsets they had before the buffers held elements inline.
#[derive(Default)]
#[repr(C)]
pub(super) struct Table {
    /// Built when a cursor first encounters a hole, then discarded by compaction.
    live_index: RefCell<Option<LiveIndex>>,
    live: Cell<usize>,
    /// Cleared before slots move; overwritten on every append. A deletion keeps the
    /// successful lookup as a known vacancy until a slot moves or a new hint replaces it.
    hint: Cell<Hint>,
    /// No live entry precedes this position, so a fresh cursor starts here. While any entry
    /// is live, the entry here is: deleting it moves the head past the holes after it, and
    /// compaction and `clear` reset it to 0.
    head: Cell<usize>,
    next_seq: Cell<u64>,
    /// Counts the times entry positions moved (compaction, `clear`) or one past the end was
    /// freed for another entry (dropping the newest).
    epoch: Cell<u64>,
    /// The number of entries, holes included (the entry vector's length), for compiled code
    /// that steps a cursor; kept equal to it by every change of that length.
    count: Cell<usize>,
    trace_layout: Cell<TraceLayout>,
    /// Entries in insertion order, deleted ones as holes.
    entries: RefCell<Entries>,
    /// Linear-probing index of the live entries' positions. A power of two, with at most a
    /// quarter of its slots occupied ([`INDEX_SPREAD`]); deletion shifts the probe run back, so a slot naming no live entry
    /// is `EMPTY`.
    slots: RefCell<Slots>,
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
        self.entries.borrow().heap_bytes()
            + self.slots.borrow().heap_bytes()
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
    /// Writes at `table` an empty table whose inline buffers are its capacity, with an empty
    /// index, and publishes both: the insertions that fit them (up to [`INLINE_ENTRIES`])
    /// append in place ([`Self::set_leaf`]) without growing or rebuilding anything. Field
    /// by field: nothing the size of a table is built and moved, and the inline entries stay
    /// unwritten. Nothing else distinguishes the result from a table without capacity.
    ///
    /// # Safety
    /// `table` is valid for writes of a `Table` and is where the table stays (its buffers
    /// point into it: [`Buf`]'s invariant).
    #[inline(always)]
    pub(super) unsafe fn open_at(table: *mut Self) {
        // SAFETY: the caller's contract; each buffer's pointer is taken from its final place.
        unsafe {
            table.write(Self {
                live_index: RefCell::new(None),
                live: Cell::new(0),
                hint: Cell::new(Hint::default()),
                head: Cell::new(0),
                next_seq: Cell::new(0),
                epoch: Cell::new(0),
                count: Cell::new(0),
                trace_layout: Cell::new(TraceLayout::default()),
                entries: RefCell::new(Buf::default()),
                slots: RefCell::new(Buf::default()),
            });
            let table = &mut *table;
            let entries = table.entries.get_mut();
            entries.ptr = NonNull::from(&mut entries.inline).cast();
            entries.cap = INLINE_ENTRIES;
            let entries = entries.ptr.as_ptr().cast_const();
            let slots = table.slots.get_mut();
            slots.inline = [MaybeUninit::new(EMPTY); INLINE_SLOTS];
            slots.ptr = NonNull::from(&mut slots.inline).cast();
            slots.cap = INLINE_SLOTS;
            slots.len = INLINE_SLOTS;
            let slots = slots.ptr.as_ptr().cast_const();
            table.trace_layout.set(TraceLayout { mask: INLINE_SLOTS - 1, slots, entries });
        }
    }

    /// The live keys in insertion order, written to the front of `keys`, when they fit it,
    /// without stepping a cursor; `None` when there are more.
    pub(super) fn copy_keys<'a>(&self, keys: &'a mut [MaybeUninit<Value>]) -> Option<&'a [Value]> {
        let live = self.live.get();
        if live > keys.len() {
            return None;
        }
        // SAFETY: as in `probe`: nothing mutates the entries while they are read here.
        let entries = unsafe { &*self.entries.as_ptr() };
        let mut count = 0;
        for entry in entries.iter().filter(|entry| entry.is_live()) {
            keys[count].write(entry.key);
            count += 1;
        }
        debug_assert_eq!(count, live);
        // SAFETY: the first `count` elements were written just above.
        Some(unsafe { core::slice::from_raw_parts(keys.as_ptr().cast::<Value>(), count) })
    }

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
            if entry.key.to_bits() == key.value.to_bits() {
                return Some(true);
            }
            if key.value.is_str() && entry.hash == key.hash {
                return None;
            }
            slot = (slot + 1) & mask;
        }
    }

    /// For a query whose equality needs its content (a `BigInt`), what a trace's hash-decided
    /// probe concludes: `Some(true)` when the first entry on the query's probe with its hash
    /// holds its key, `Some(false)` when an empty bucket ends the probe first. `None` for an
    /// unallocated table, or another key with the same hash first (the trace's key check
    /// would fail).
    pub(super) fn trace_hash_hit(&self, key: Key) -> Option<bool> {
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
                return same_key(entry.key, key.value).then_some(true);
            }
            slot = (slot + 1) & mask;
        }
    }

    /// Fixed offset of the native-sized live count in the private table object.
    pub(super) const LIVE_OFFSET: i64 = {
        assert!(align_of::<Self>() <= align_of::<native::Native>());
        #[cfg(target_pointer_width = "64")]
        assert!(size_of::<usize>() == size_of::<i64>());
        (size_of::<native::Native>() + offset_of!(Self, live)) as i64
    };

    /// Fixed offset of the native-sized head position: with any live entry, the position of
    /// the first one (every earlier entry is a hole), so a trace reads the first key or value
    /// at `entries + head * stride`.
    pub(super) const HEAD_OFFSET: i64 = (size_of::<native::Native>() + offset_of!(Self, head)) as i64;

    /// Fixed offset of the native-sized entry count, holes included.
    pub(super) const COUNT_OFFSET: i64 = (size_of::<native::Native>() + offset_of!(Self, count)) as i64;

    /// Fixed offset of the `u64` epoch a cursor's position is valid in.
    pub(super) const EPOCH_OFFSET: i64 = (size_of::<native::Native>() + offset_of!(Self, epoch)) as i64;

    /// Fixed offset of the hint's entry position, a `u32`: [`EMPTY`] for none (a known vacancy
    /// or no hint), else the position of the live entry the last helper or interpreter lookup
    /// found or added, at [`TRACE_ENTRY_LAYOUT`] from the published entry buffer.
    pub(super) const HINT_POS_OFFSET: i64 = (size_of::<native::Native>()
        + offset_of!(Self, hint)
        + offset_of!(Hint, pos)) as i64;

    /// The key of the entry the hint names, for a trace that compares a query with it by
    /// content ([`Self::HINT_POS_OFFSET`]).
    pub(super) fn hinted_key(&self) -> Option<Value> {
        let pos = self.hint.get().pos;
        if pos == EMPTY {
            return None;
        }
        self.entries.borrow().get(pos as usize).filter(|entry| entry.is_live()).map(|entry| entry.key)
    }

    /// Fixed offset of the published entry buffer address ([`TraceLayout`]).
    pub(super) const ENTRIES_OFFSET: i64 =
        (size_of::<native::Native>() + offset_of!(Self, trace_layout) + offset_of!(TraceLayout, entries)) as i64;

    /// Number of live entries.
    pub(super) fn len(&self) -> usize {
        self.live.get()
    }

    /// [`Key::fast`] of a query of this table. A string whose hash is not cached yet (a key
    /// built afresh for each lookup, such as a template literal) that equals the hinted
    /// entry's key takes that key's hash instead of hashing its contents: a string key's hash
    /// is its content hash, so a repeated lookup of one spelling hashes it only once.
    #[inline]
    pub(super) fn key_fast(&self, rt: &Rt, value: Value) -> Option<Key> {
        if let Some(text) = Gc::<Str>::exact(value)
            && string::cached_hash(text).is_none()
            && let Some(hash) = self.hinted_text_hash(text)
        {
            return Some(Key { value, hash });
        }
        Key::fast(rt, value)
    }

    /// [`Key::new`] of a query of this table, as [`Self::key_fast`].
    #[inline]
    pub(super) fn key(&self, rt: &mut Rt, value: Value) -> Key {
        match self.key_fast(rt, value) {
            Some(key) => key,
            None => Key::new(rt, value),
        }
    }

    /// The hash of the hinted entry's key when that key is a string equal to `text`.
    fn hinted_text_hash(&self, text: Gc<Str>) -> Option<u64> {
        let pos = self.hint.get().pos;
        if pos == EMPTY {
            return None;
        }
        // SAFETY: as in `probe`. The lookup is bounds-checked and a hole's key is no string,
        // so any position the hint holds is safe to read.
        let entries = unsafe { &*self.entries.as_ptr() };
        let entry = entries.get(pos as usize)?;
        let stored = Gc::<Str>::exact(entry.key)?;
        string::eq(stored, text).then_some(entry.hash)
    }

    /// The slot and entry position of `key`, or the empty slot that ends its probe (where it
    /// is inserted), from the epoch-valid hint when that names the query.
    #[inline]
    fn probe(&self, rt: &Rt, key: Key) -> Result<(usize, usize, &Entry), usize> {
        // SAFETY: Table is thread-confined. No caller holds a mutable borrow of either
        // buffer on entry, and comparison neither allocates nor reenters the runtime.
        // Callers consume the entry before mutating either buffer; only its value Cell
        // may be written through the returned reference.
        let (slots, entries) = unsafe { (&*self.slots.as_ptr(), &*self.entries.as_ptr()) };
        let hint = self.hint.get();
        if hint.bits == key.value.to_bits()
            && (!key.value.is_heap() || hint.epoch == rt.heap().collection_count())
        {
            if hint.pos == EMPTY {
                return Err(hint.slot);
            }
            // SAFETY: positions that move invalidate the hint. Deletion sets pos to EMPTY.
            let entry = unsafe { entries.get_unchecked(hint.pos as usize) };
            return Ok((hint.slot, hint.pos as usize, entry));
        }
        let mask = slots.len().checked_sub(1).ok_or(0_usize)?;
        let mut slot = home(key.hash, mask);
        loop {
            // SAFETY: the power-of-two mask bounds each slot and every occupied
            // slot holds the position of a live entry.
            let pos = unsafe { *slots.get_unchecked(slot) };
            if pos == EMPTY {
                return Err(slot);
            }
            let entry = unsafe { entries.get_unchecked(pos as usize) };
            if entry.key.to_bits() == key.value.to_bits()
                || (entry.hash == key.hash
                    && key.value.is_heap()
                    && same_heap_key(entry.key, key.value))
            {
                self.remember(rt, key.value, slot, pos);
                return Ok((slot, pos as usize, entry));
            }
            slot = (slot + 1) & mask;
        }
    }

    #[inline]
    fn remember(&self, rt: &Rt, key: Value, slot: usize, pos: u32) {
        let epoch = if key.is_heap() { rt.heap().collection_count() } else { 0 };
        self.hint.set(Hint { bits: key.to_bits(), epoch, slot, pos });
    }

    #[inline]
    fn find(&self, rt: &Rt, key: Key) -> Option<(usize, usize, &Entry)> {
        self.probe(rt, key).ok()
    }

    #[inline]
    pub(super) fn get(&self, rt: &Rt, key: Key) -> Option<Value> {
        self.find(rt, key).map(|(_, _, entry)| entry.value.get())
    }

    #[inline]
    pub(super) fn has(&self, rt: &Rt, key: Key) -> bool {
        self.find(rt, key).is_some()
    }

    /// The slot and entry of a [`Key::leaf`] key, or the empty slot that ends its probe (0 in
    /// a table without an index), found without a call and without touching the hint. `None`
    /// when only a comparison that calls can tell: a string key met another string with its
    /// hash that is too long to compare here ([`string::eq_short`]).
    #[inline(always)]
    fn peek(&self, key: Key) -> Option<Result<(usize, &Entry), usize>> {
        // SAFETY: as in `probe`.
        let (slots, entries) = unsafe { (&*self.slots.as_ptr(), &*self.entries.as_ptr()) };
        let Some(mask) = slots.len().checked_sub(1) else {
            return Some(Err(0));
        };
        let mut slot = home(key.hash, mask);
        loop {
            // SAFETY: as in `probe`.
            let pos = unsafe { *slots.get_unchecked(slot) };
            if pos == EMPTY {
                return Some(Err(slot));
            }
            // SAFETY: as in `probe`.
            let entry = unsafe { entries.get_unchecked(pos as usize) };
            if entry.hash == key.hash {
                if entry.key.to_bits() == key.value.to_bits() {
                    return Some(Ok((slot, entry)));
                }
                // Only two strings or two BigInts are the same key without being the same
                // object.
                if key.value.is_heap() {
                    match same_leaf_key(entry.key, key.value) {
                        Some(true) => return Some(Ok((slot, entry))),
                        Some(false) => {}
                        None => return None,
                    }
                }
            }
            slot = (slot + 1) & mask;
        }
    }

    /// [`Self::get`] of a [`Key::leaf`] key without a call; the outer `None` when
    /// [`Self::peek`] cannot tell.
    #[inline(always)]
    pub(super) fn get_leaf(&self, key: Key) -> Option<Option<Value>> {
        match self.peek(key) {
            Some(Ok((_, entry))) => Some(Some(entry.value.get())),
            Some(Err(_)) => Some(None),
            None => None,
        }
    }

    /// [`Self::has`] of a [`Key::leaf`] key without a call; `None` when [`Self::peek`]
    /// cannot tell.
    #[inline(always)]
    pub(super) fn has_leaf(&self, key: Key) -> Option<bool> {
        match self.peek(key) {
            Some(found) => Some(found.is_ok()),
            None => None,
        }
    }

    /// [`Self::set`] of a [`Key::leaf`] key where it calls nothing: the value of an existing
    /// entry is replaced, a new entry goes into spare capacity and the empty slot ending its
    /// probe. `false` leaves the table unchanged for [`Self::set`]: [`Self::peek`] cannot
    /// tell, or the append needs what [`Self::append`] does out of line (a larger index or
    /// entry buffer, the cursor index).
    ///
    /// # Safety
    /// The store needs no barrier: neither `key` nor `value` is a heap reference, or the
    /// owner's header lacks `WATCH`, with nothing run since that test.
    #[inline(always)]
    pub(super) unsafe fn set_leaf(&self, rt: &Rt, key: Key, value: Value) -> bool {
        let slot = match self.peek(key) {
            Some(Ok((_, entry))) => {
                entry.value.set(value);
                return true;
            }
            Some(Err(slot)) => slot,
            None => return false,
        };
        // SAFETY: as in `probe`; `peek`'s borrows ended with its result, and nothing runs
        // between here and the last store.
        let (slots, entries, cursor_index) =
            unsafe { (&mut *self.slots.as_ptr(), &mut *self.entries.as_ptr(), &*self.live_index.as_ptr()) };
        let live = self.live.get() + 1;
        let pos = entries.len();
        // The index stays at most a quarter occupied, as `append` keeps it.
        if live * INDEX_SPREAD > slots.len()
            || pos >= EMPTY as usize
            || cursor_index.is_some()
        {
            return false;
        }
        if pos == entries.capacity() {
            return false;
        }
        let seq = self.next_seq.get();
        entries.push(Entry { key: key.value, value: Cell::new(value), hash: key.hash, seq });
        self.count.set(pos + 1);
        self.next_seq.set(seq + 1);
        // SAFETY: `peek` gave an empty slot of this index, which is not empty (`live * INDEX_SPREAD`
        // exceeds a length of zero).
        unsafe { *slots.get_unchecked_mut(slot) = pos as u32 };
        self.remember(rt, key.value, slot, pos as u32);
        self.live.set(live);
        true
    }

    /// [`Self::delete`] of a [`Key::leaf`] key where it calls nothing and moves no entry:
    /// whether it was present, `None` with nothing changed when [`Self::peek`] cannot tell
    /// or the removal would compact. Like [`Self::delete_noalloc`] it leaves the empty slot
    /// that now ends the key's probe as the hint's known vacancy, for a reinsertion of the key.
    // Out of line: the interpreter's leaf handler inlines the other leaves, and this one would
    // crowd their registers; the removal calls out anyway.
    #[inline(never)]
    pub(super) fn delete_leaf(&self, rt: &Rt, key: Key) -> Option<bool> {
        let Ok((slot, _)) = self.peek(key)? else {
            return Some(false);
        };
        let live = self.live.get() - 1;
        let mut entries = self.entries.borrow_mut();
        if Self::needs_compaction(entries.len(), live) {
            return None;
        }
        // SAFETY: `peek` found the key at this slot of the index.
        let pos = unsafe { *(&*self.slots.as_ptr()).get_unchecked(slot) } as usize;
        let vacancy = self.remove_entry(&mut entries, slot, pos, live);
        let epoch = if key.value.is_heap() { rt.heap().collection_count() } else { 0 };
        self.hint.set(Hint { bits: key.value.to_bits(), epoch, slot: vacancy, pos: EMPTY });
        Some(true)
    }

    /// Compare insertion-ordered entries without materializing JS iterators. Probe by
    /// SameValueZero first; distinct object keys can still match structurally. `child`
    /// must not mutate either table or run guest code while entries are borrowed.
    pub(super) fn deep_equal(
        &self, rt: &Rt, other: &Self, map: bool, mut child: impl FnMut(Value, Value) -> Option<bool>,
    ) -> Option<bool> {
        if self.len() != other.len() {
            return Some(false);
        }
        for entry in self.entries.borrow().iter().filter(|entry| entry.is_live()) {
            let key = Key { value: entry.key, hash: entry.hash };
            let hit = other.get(rt, key);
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

    /// Commit an inline probe's definite miss. `slot` is the terminating EMPTY
    /// bucket; `append` may reindex it.
    pub(super) fn append_probed(
        &self, rt: &mut Rt, owner: Value, key: Value, hash: u64, value: Value, slot: usize,
    ) -> PyResult<()> {
        self.append(rt, owner, Key { value: key, hash }, value, slot)
    }

    /// Commit an inline probe's hit. Unlike `find` the inline probe did not update
    /// the hint: do not retain an unrelated query as a remembered vacancy.
    pub(super) fn delete_probed(&self, rt: &mut Rt, owner: Value, slot: usize) {
        // SAFETY: the inline probe found a live entry in this slot of the index, which has
        // not changed since.
        let pos = unsafe { *(&*self.slots.as_ptr()).get_unchecked(slot) } as usize;
        let live = self.live.get() - 1;
        let mut entries = self.entries.borrow_mut();
        if Self::needs_compaction(entries.len(), live) {
            drop(entries);
            self.delete_compacting(rt, owner, pos);
        } else {
            self.remove_entry(&mut entries, slot, pos, live);
            self.hint.set(Hint::default());
        }
    }

    /// Sets `key` to `value`, keeping the position (and original key) of an existing entry.
    pub(super) fn set(&self, rt: &mut Rt, owner: Value, key: Key, value: Value) -> PyResult<()> {
        match self.probe(rt, key) {
            Ok((_, _, entry)) => {
                Self::replace(rt, owner, entry, value);
                Ok(())
            }
            Err(vacant) => self.append(rt, owner, key, value, vacant),
        }
    }

    /// One counter step at `key`: an int value plus one, or a new last entry of 1 for an
    /// absent key, as `map.set(key, (map.get(key) ?? 0) + 1)` leaves the table; the new count.
    /// `None`, with the table unchanged, for a present value that is not an int or a sum
    /// past the int range.
    pub(super) fn increment(&self, rt: &mut Rt, owner: Value, key: Key) -> Option<PyResult<Value>> {
        match self.probe(rt, key) {
            Ok((_, _, entry)) => {
                let value = entry.value.get();
                let count = if value.is_int() { Value::int(value.as_int() + 1)? } else { return None };
                // An immediate: no barrier.
                entry.value.set(count);
                Some(Ok(count))
            }
            Err(vacant) => {
                let one = Value::int(1).expect("small int");
                Some(self.append(rt, owner, key, one, vacant).map(|()| one))
            }
        }
    }

    /// Updates an existing value without allocating; a miss leaves the table unchanged.
    #[inline]
    pub(super) fn set_existing(&self, rt: &Rt, owner: Value, key: Key, value: Value) -> bool {
        let Some((_, _, entry)) = self.find(rt, key) else {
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

    /// Appends the absent `key`, whose probe ended at the empty `slot` (any slot for a table
    /// without an index). The entry that fits the spare capacity under the index's load
    /// limit is a handful of stores; growth, reindexing and the cursor index are out of line.
    #[inline]
    fn append(&self, rt: &mut Rt, owner: Value, key: Key, value: Value, slot: usize) -> PyResult<()> {
        // SAFETY: as in `append_slow`; the cursor index is only read.
        let (entries, slots, cursor_index) =
            unsafe { (&mut *self.entries.as_ptr(), &mut *self.slots.as_ptr(), &*self.live_index.as_ptr()) };
        let live = self.live.get() + 1;
        let pos = entries.len();
        if live * INDEX_SPREAD > slots.len() || pos >= entries.capacity() || pos >= EMPTY as usize || cursor_index.is_some() {
            return self.append_slow(rt, owner, key, value, slot);
        }
        let seq = self.next_seq.get();
        entries.push(Entry { key: key.value, value: Cell::new(value), hash: key.hash, seq });
        self.count.set(pos + 1);
        self.next_seq.set(seq + 1);
        // SAFETY: the caller's probe of this index, which is not empty, ended at `slot`.
        unsafe { *slots.get_unchecked_mut(slot) = pos as u32 };
        self.remember(rt, key.value, slot, pos as u32);
        self.live.set(live);
        if key.value.is_heap() || value.is_heap() {
            barrier(rt, owner);
        }
        Ok(())
    }

    #[inline(never)]
    fn append_slow(&self, rt: &mut Rt, owner: Value, key: Key, value: Value, mut slot: usize) -> PyResult<()> {
        let live = self.live.get() + 1;
        // SAFETY: Table is thread-confined, no caller holds a borrow of either buffer, and
        // nothing runs guest code, allocates on the GC heap or reenters the table before the
        // last use of both references (the entry count stored below).
        let (entries, slots) = unsafe { (&mut *self.entries.as_ptr(), &mut *self.slots.as_ptr()) };
        let pos = entries.len();
        let Some(index) = u32::try_from(pos).ok().filter(|&index| index != EMPTY) else {
            return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
        };
        let reindex = live * INDEX_SPREAD > slots.len();
        if reindex {
            Self::reindex(slots, entries, live);
            let mask = slots.len() - 1;
            slot = home(key.hash, mask);
            while slots[slot] != EMPTY {
                slot = (slot + 1) & mask;
            }
        }
        let layout_changed = reindex || pos == entries.capacity();
        let seq = self.next_seq.get();
        self.next_seq.set(seq + 1);
        entries.push(Entry { key: key.value, value: Cell::new(value), hash: key.hash, seq });
        self.count.set(pos + 1);

        slots[slot] = index;
        self.remember(rt, key.value, slot, index);
        self.live.set(live);

        // Inline buffers hold no external bytes to account for.
        let mut capacity_changed = layout_changed && (entries.capacity() > INLINE_ENTRIES || slots.capacity() > INLINE_SLOTS);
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
        self.delete_noalloc(rt, key).unwrap_or_else(|pos| {
            self.delete_compacting(rt, owner, pos);
            true
        })
    }

    /// Deletes without allocating, or gives the entry position to delete by compaction.
    #[inline]
    pub(super) fn delete_noalloc(&self, rt: &Rt, key: Key) -> Result<bool, usize> {
        let Some((slot, pos, _)) = self.find(rt, key) else {
            return Ok(false);
        };
        let live = self.live.get() - 1;
        let mut entries = self.entries.borrow_mut();
        if Self::needs_compaction(entries.len(), live) {
            return Err(pos);
        }
        // `find` left the hint naming this query.
        let hint = self.hint.get();
        let vacancy = self.remove_entry(&mut entries, slot, pos, live);
        self.hint.set(Hint { slot: vacancy, pos: EMPTY, ..hint });
        Ok(true)
    }

    /// Removes the oldest live entry, the one at the head, as [`Self::delete`] of its key does
    /// (an LRU eviction, `map.delete(map.keys().next().value)`), finding its bucket by its
    /// hash and position without comparing keys. `false` for an empty table.
    pub(super) fn delete_front(&self, rt: &mut Rt, owner: Value) -> bool {
        let head = self.head.get();
        let slot = {
            let entries = self.entries.borrow();
            let Some(entry) = entries.get(head).filter(|entry| entry.is_live()) else {
                return false;
            };
            let slots = self.slots.borrow();
            let mask = slots.len() - 1;
            // The live entry's bucket lies on its probe run from its home.
            let mut slot = home(entry.hash, mask);
            while slots[slot] as usize != head {
                slot = (slot + 1) & mask;
            }
            slot
        };
        let live = self.live.get() - 1;
        let mut entries = self.entries.borrow_mut();
        if Self::needs_compaction(entries.len(), live) {
            drop(entries);
            self.delete_compacting(rt, owner, head);
        } else {
            self.remove_entry(&mut entries, slot, head, live);
            self.hint.set(Hint::default());
        }
        true
    }

    const fn needs_compaction(len: usize, live: usize) -> bool {
        let holes = len - live;
        holes >= MIN_COMPACT_HOLES && holes > live
    }

    /// Removes the live entry at `pos`, which `slot` indexes, leaving `live` entries: unindexes
    /// it ([`Self::unindex`]) and leaves a hole at `pos`, or drops it when it is the newest
    /// entry. Returns the empty slot that now ends the removed key's probe. Slots move, so the
    /// caller replaces the hint.
    #[inline]
    fn remove_entry(&self, entries: &mut Entries, slot: usize, pos: usize, live: usize) -> usize {
        // SAFETY: Table is thread-confined; the caller holds only the entries, and nothing
        // here reenters the table, so these are the only references to the index and the
        // cursor index until this returns.
        let (slots, cursor_index) = unsafe { (&mut *self.slots.as_ptr(), &mut *self.live_index.as_ptr()) };
        let vacancy = Self::unindex(slots, entries, slot);
        if let Some(index) = cursor_index {
            index.remove(pos);
        }
        if pos + 1 == entries.len() {
            // The newest entry leaves no hole: deleting and re-adding the last key (a toggle,
            // a stack) never compacts. Its position will name the next entry, so cursors past
            // it re-find theirs by sequence number.
            entries.pop();
            self.count.set(pos);
            self.epoch.set(self.epoch.get() + 1);
            self.head.set(self.head.get().min(pos));
            self.live.set(live);
            return vacancy;
        }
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
        vacancy
    }

    /// Backward-shift deletion of the bucket `gap`: each later entry of its probe run whose
    /// home does not lie after the gap (cyclically) moves into it, and the gap moves on to the
    /// entry's old bucket, until an empty bucket ends the run. Every key stays reachable from
    /// its home without passing an empty bucket, and every bucket from the removed key's home
    /// to the returned one, which is left empty, stays occupied: it ends that key's probe.
    fn unindex(slots: &mut [u32], entries: &[Entry], mut gap: usize) -> usize {
        debug_assert!(slots.len().is_power_of_two() && gap < slots.len());
        let mask = slots.len() - 1;
        let mut slot = gap;
        loop {
            slot = (slot + 1) & mask;
            // SAFETY: `mask` is `slots.len() - 1` for a power-of-two `slots`; every
            // non-EMPTY slot names a live entry in `entries`.
            let pos = unsafe { *slots.get_unchecked(slot) };
            if pos == EMPTY {
                break;
            }
            // SAFETY: every non-EMPTY slot names a live entry in `entries`.
            let home = home(unsafe { entries.get_unchecked(pos as usize) }.hash, mask);
            if slot.wrapping_sub(home) & mask >= slot.wrapping_sub(gap) & mask {
                // SAFETY: `gap` is masked below `slots.len()`.
                unsafe { *slots.get_unchecked_mut(gap) = pos };
                gap = slot;
            }
        }
        // SAFETY: `gap` is masked below `slots.len()`.
        unsafe { *slots.get_unchecked_mut(gap) = EMPTY };
        gap
    }

    /// Empties the table; cursors continue with entries added afterwards.
    pub(super) fn clear(&self, rt: &mut Rt, owner: Value) {
        self.entries.borrow_mut().reset();
        *self.live_index.borrow_mut() = None;
        self.slots.borrow_mut().reset();
        self.hint.set(Hint::default());
        self.live.set(0);
        self.head.set(0);
        self.count.set(0);
        self.epoch.set(self.epoch.get() + 1);
        self.refresh_trace_layout();
        native::sync_external::<Self>(rt, &owner);
    }

    /// A cursor before every entry, at the head under the current epoch: what
    /// `Cursor::default()` resolves to on its first step, so that step needs no epoch catch-up.
    pub(super) fn start(&self) -> Cursor {
        Cursor { seq: 0, pos: self.head.get(), epoch: self.epoch.get() }
    }

    /// The live entry at `cursor` while the entry positions have not moved since its last
    /// step, copied before the table can be mutated, advancing `cursor` past it as
    /// [`Self::next`] does; `None`, leaving `cursor` alone, for a moved table, a hole or the end.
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

    /// What [`Self::next`] does at `cursor` when compiled code can tell from the cursor's
    /// position alone (its epoch current): `Some(true)` when it passes the live entry there,
    /// `Some(false)` when the position is at or past the last entry and it ends. `None` for a
    /// moved table or a hole there.
    pub(super) fn trace_position(&self, cursor: Cursor) -> Option<bool> {
        if cursor.epoch != self.epoch.get() {
            return None;
        }
        match self.entries.borrow().get(cursor.pos) {
            Some(entry) => entry.is_live().then_some(true),
            None => Some(false),
        }
    }

    /// The live entries [`Self::next`] still passes from `cursor` unless the table changes,
    /// when the counts tell: past the end, at or before the head, or with no hole after the
    /// head. `None` for a cursor among holes or of an older epoch that already passed entries.
    pub(super) fn left(&self, cursor: Cursor) -> Option<usize> {
        let (count, live, head) = (self.count.get(), self.live.get(), self.head.get());
        if cursor.epoch != self.epoch.get() {
            return (cursor.seq == 0).then_some(live);
        }
        let pos = cursor.pos.max(head);
        if pos >= count {
            Some(0)
        } else if pos == head {
            Some(live)
        } else if count - head == live {
            Some(count - pos)
        } else {
            None
        }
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
            self.count.set(entries.len());
            // A table that deletes as fast as it appends (an LRU cache) refills the same
            // capacity before its next compaction: only a much smaller table gives memory back.
            let wanted = (live * 2).max(8);
            if entries.capacity() > wanted * 4 {
                entries.set_capacity(wanted);
            }
            Self::reindex(&mut self.slots.borrow_mut(), &entries, live);
        }
        self.live.set(live);
        self.head.set(0);
        self.epoch.set(self.epoch.get() + 1);
        self.hint.set(Hint::default());
        self.refresh_trace_layout();
        native::sync_external::<Self>(rt, &owner);
    }

    /// Rebuilds the index with room for `count` live entries at most a quarter full.
    fn reindex(slots: &mut Slots, entries: &[Entry], count: usize) {
        let size = (count * INDEX_SPREAD).max(8).next_power_of_two();
        let mask = size - 1;
        // A compaction keeps the size, and with it the allocation.
        slots.refill(EMPTY, size);
        debug_assert_eq!(slots.len(), size);
        for (pos, entry) in entries.iter().enumerate().filter(|(_, entry)| entry.is_live()) {
            let mut slot = home(entry.hash, mask);
            // SAFETY: `mask` is `size - 1` (power of two) and `slots.len() == size`; at
            // least three quarters of the slots are EMPTY, so the loop terminates.
            unsafe {
                while *slots.get_unchecked(slot) != EMPTY {
                    slot = (slot + 1) & mask;
                }
                *slots.get_unchecked_mut(slot) = pos as u32;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Cell, Cursor, EMPTY, Entry, Key, LiveIndex, Table, Value};

    /// Every occupied bucket names a live entry, and only live entries are indexed.
    fn assert_index_live(table: &Table) {
        let slots = table.slots.borrow();
        let entries = table.entries.borrow();
        let indexed = slots.iter().filter(|&&pos| pos != EMPTY).count();
        assert_eq!(indexed, table.len());
        assert_eq!(table.count.get(), entries.len(), "the published entry count");
        assert!(slots.iter().filter(|&&pos| pos != EMPTY).all(|&pos| entries[pos as usize].is_live()));
    }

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
            assert_index_live(table);
            assert_eq!(next(rt, &mut cursor), Some(c.value));
            assert_eq!(next(rt, &mut cursor), Some(b.value));
            assert_eq!(next(rt, &mut cursor), None);

            assert!(table.delete(rt, owner, a));
            let other = key(4, 4);
            table.set(rt, owner, other, other.value).unwrap();
            // Deleting a shifts the rest of its wrapping run back. Further deletes in the
            // run must keep every later key reachable.
            assert_eq!(table.get(rt, c), Some(Value::TRUE));
            assert!(table.delete(rt, owner, c));
            assert_eq!(table.get(rt, b), Some(Value::FALSE));
            assert!(table.has(rt, other));
            assert!(!table.has(rt, a) && !table.has(rt, c));

            // Grow with entry holes outstanding. The new index contains only live
            // positions and must not subsequently reuse a slot from the old index.
            for k in [key(5, 2), key(6, 3), key(7, 7)] {
                table.set(rt, owner, k, k.value).unwrap();
            }
            assert_index_live(table);
            assert_eq!(table.len(), 5);
            assert_eq!(table.get(rt, b), Some(Value::FALSE));
            // Two deletions from the front of a wrapping run shift it back twice. A miss
            // must still probe the whole run; reinserting an equal live key is an update.
            table.clear(rt, owner);
            let keys = [key(10, 7), key(11, 7), key(12, 7), key(13, 7)];
            for k in keys {
                table.set(rt, owner, k, k.value).unwrap();
            }
            assert!(table.delete(rt, owner, keys[0]));
            assert!(table.delete(rt, owner, keys[1]));
            assert_index_live(table);
            let new_key = key(14, 7);
            assert!(!table.has(rt, new_key));
            table.set(rt, owner, keys[3], Value::TRUE).unwrap();
            table.set(rt, owner, new_key, Value::FALSE).unwrap();
            assert_index_live(table);
            assert_eq!(table.len(), 3);
            assert_eq!(table.get(rt, keys[2]), Some(keys[2].value));
            assert_eq!(table.get(rt, keys[3]), Some(Value::TRUE));
            assert_eq!(table.get(rt, new_key), Some(Value::FALSE));
        });
    }

    /// What compiled code reads off a cursor matches the walk: [`Table::left`] counts the
    /// entries [`Table::next`] still yields, and [`Table::trace_position`] predicts its step
    /// (the live entry at the position, or the end), through deletions ahead of and behind
    /// the cursor, re-insertions, compaction and `clear`.
    #[test]
    fn cursor_counts_and_positions_predict_the_walk() {
        let mut vm = crate::Interpreter::new(Default::default()).expect("interpreter");
        let rt = &mut vm.main_context_mut().rt;
        let ty = super::super::private_type(rt, &super::super::TABLE_TYPE).expect("table type");
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, super::native::alloc(rt, ty, Table::default()).expect("table"));
            let owner = roots[0];
            let table = super::of(&owner);
            let key = |n: i64| Key { value: Value::int(n).unwrap(), hash: n as u64 * 0x9e37_79b9 };
            for n in 0..64 {
                table.set(rt, owner, key(n), key(n).value).unwrap();
            }
            let check = |rt: &mut super::Rt, cursor: Cursor| {
                let mut walk = cursor;
                let mut rest = 0;
                while table.next(rt, owner, &mut walk).is_some() {
                    rest += 1;
                }
                if let Some(left) = table.left(cursor) {
                    assert_eq!(left, rest, "left at {:?}", cursor.parts());
                }
                let mut step = cursor;
                let (pos, _, _) = cursor.parts();
                match table.trace_position(cursor) {
                    Some(true) => {
                        assert!(table.next(rt, owner, &mut step).is_some());
                        assert_eq!(step.parts().0, pos + 1);
                    }
                    Some(false) => assert!(table.next(rt, owner, &mut step).is_none()),
                    None => {}
                }
            };
            let mut cursor = table.start();
            assert_eq!(table.left(cursor), Some(64));
            for round in 0..200_i64 {
                check(rt, cursor);
                match round % 7 {
                    0 => { table.delete(rt, owner, key((round * 5) % 64)); }
                    1 => { table.set(rt, owner, key((round * 5) % 64), Value::TRUE).unwrap(); }
                    2 => { table.set(rt, owner, key(100 + round), Value::FALSE).unwrap(); }
                    3 if round % 50 == 3 => table.clear(rt, owner),
                    _ => {}
                }
                check(rt, cursor);
                if table.next(rt, owner, &mut cursor).is_none() {
                    cursor = table.start();
                }
            }
            assert_index_live(table);
        });
    }

    /// A counter step adds one to an int count, starts an absent key at 1 as a new last
    /// entry, and leaves the table alone for a value that is not an int or a count at the end
    /// of the int range.
    #[test]
    fn increment_counts_ints_and_declines_the_rest() {
        let mut vm = crate::Interpreter::new(Default::default()).expect("interpreter");
        let rt = &mut vm.main_context_mut().rt;
        let ty = super::super::private_type(rt, &super::super::TABLE_TYPE).expect("table type");
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, super::native::alloc(rt, ty, Table::default()).expect("table"));
            let owner = roots[0];
            let table = super::of(&owner);
            let key = |n: i64| Key { value: Value::int(n).unwrap(), hash: n as u64 * 0x9e37_79b9 };
            table.set(rt, owner, key(1), Value::int(41).unwrap()).unwrap();
            table.set(rt, owner, key(2), Value::TRUE).unwrap();
            table.set(rt, owner, key(3), Value::int(Value::INT_MAX).unwrap()).unwrap();
            let step = |rt: &mut super::Rt, n| table.increment(rt, owner, key(n)).map(|count| count.unwrap());
            assert_eq!(step(rt, 1), Value::int(42));
            assert_eq!(step(rt, 4), Value::int(1));
            assert_eq!(step(rt, 4), Value::int(2));
            assert_eq!(step(rt, 2), None);
            assert_eq!(step(rt, 3), None);
            assert_eq!(table.get(rt, key(2)), Some(Value::TRUE));
            assert_eq!(table.get(rt, key(3)), Value::int(Value::INT_MAX));
            let mut cursor = table.start();
            let mut order = Vec::new();
            while let Some((k, _)) = table.next(rt, owner, &mut cursor) {
                order.push(k.as_int());
            }
            assert_eq!(order, [1, 2, 3, 4]);
            assert_index_live(table);
        });
    }

    /// An LRU cache's churn (evicting the oldest entry by `delete_front` or by `delete` of its
    /// key, touching a key by delete and re-insert) keeps every key reachable and the order,
    /// through compactions.
    #[test]
    fn evictions_keep_keys_and_order_through_compactions() {
        let mut vm = crate::Interpreter::new(Default::default()).expect("interpreter");
        let rt = &mut vm.main_context_mut().rt;
        let ty = super::super::private_type(rt, &super::super::TABLE_TYPE).expect("table type");
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, super::native::alloc(rt, ty, Table::default()).expect("table"));
            let owner = roots[0];
            let table = super::of(&owner);
            let key = |n: i64| Key { value: Value::int(n).unwrap(), hash: (n as u64 % 7) * 0x9e37_79b9 };
            let mut model: Vec<i64> = Vec::new();
            let mut seed = 0x2545_f491_4f6c_dd1d_u64;
            for round in 0..5000 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let n = (seed % 300) as i64;
                if let Some(at) = model.iter().position(|&m| m == n) {
                    // A touch: delete and re-insert moves the key to the end.
                    assert!(table.delete(rt, owner, key(n)));
                    model.remove(at);
                } else if model.len() >= 40 {
                    let oldest = model.remove(0);
                    if round % 2 == 0 {
                        assert!(table.delete_front(rt, owner));
                    } else {
                        assert!(table.delete(rt, owner, key(oldest)));
                    }
                }
                table.set(rt, owner, key(n), Value::int(n).unwrap()).unwrap();
                model.push(n);
                assert_index_live(table);
            }
            for &n in &model {
                assert_eq!(table.get(rt, key(n)), Value::int(n));
            }
            let mut cursor = table.start();
            let mut order = Vec::new();
            while let Some((k, _)) = table.next(rt, owner, &mut cursor) {
                order.push(k.as_int());
            }
            assert_eq!(order, model);
        });
    }

    /// Random sets and deletes of keys with few distinct hashes (long probe runs that wrap)
    /// agree with an insertion-ordered model after every step: every key stays reachable after
    /// the backward shifts, only live entries are indexed, and iteration keeps the order.
    #[test]
    fn random_deletes_keep_every_key_reachable_and_the_order() {
        let mut vm = crate::Interpreter::new(Default::default()).expect("interpreter");
        let rt = &mut vm.main_context_mut().rt;
        let ty = super::super::private_type(rt, &super::super::TABLE_TYPE).expect("table type");
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, super::native::alloc(rt, ty, Table::default()).expect("table"));
            let owner = roots[0];
            let table = super::of(&owner);
            let key = |n: i64| Key { value: Value::int(n).unwrap(), hash: (n as u64 % 5) * 3 + 5 };
            let mut model: Vec<(i64, i64)> = Vec::new();
            let mut seed = 0x2545_f491_4f6c_dd1d_u64;
            for step in 0..4000_i64 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let n = (seed % 24) as i64;
                let at = model.iter().position(|&(k, _)| k == n);
                if (seed >> 32) % 3 == 0 {
                    assert_eq!(table.delete(rt, owner, key(n)), at.is_some(), "delete {n} at step {step}");
                    if let Some(at) = at {
                        model.remove(at);
                    }
                } else {
                    table.set(rt, owner, key(n), Value::int(step).unwrap()).unwrap();
                    match at {
                        Some(at) => model[at].1 = step,
                        None => model.push((n, step)),
                    }
                }
                assert_index_live(table);
                for n in 0..24 {
                    let want = model.iter().find(|&&(k, _)| k == n).map(|&(_, v)| Value::int(v).unwrap());
                    assert_eq!(table.get(rt, key(n)), want, "key {n} at step {step}");
                }
                let mut cursor = table.start();
                let mut seen = Vec::new();
                while let Some((k, v)) = table.next(rt, owner, &mut cursor) {
                    seen.push((k.as_int(), v.as_int()));
                }
                assert_eq!(seen, model, "order at step {step}");
            }
        });
    }

    #[test]
    fn equal_string_query_reuses_live_and_vacant_slots_only_in_its_gc_epoch() {
        let mut vm = crate::Interpreter::new(Default::default()).expect("interpreter");
        let rt = &mut vm.main_context_mut().rt;
        let ty = super::super::private_type(rt, &super::super::TABLE_TYPE).expect("table type");
        abi::rooted(rt, 4, |rt, roots| {
            roots.set(0, super::native::alloc(rt, ty, Table::default()).unwrap());
            for (i, s) in ["shared spelling", "shared spelling", "other spelling"].into_iter().enumerate() {
                roots.set(i + 1, super::string::from_str(rt, s).unwrap());
            }
            // A distinct but equal query and an unequal key behind it in the same probe run.
            let [a, query, b] = [roots[1], roots[2], roots[3]].map(|value| Key { value, hash: 7 });
            assert_ne!(a.value.to_bits(), query.value.to_bits());
            let owner = roots[0];
            let table = super::of(&owner);
            table.set(rt, owner, a, Value::TRUE).unwrap();
            table.set(rt, owner, b, Value::FALSE).unwrap();
            assert_eq!(table.get(rt, query), Some(Value::TRUE));
            let live_hint = table.hint.get();
            assert_eq!(live_hint.bits, query.value.to_bits());
            let mut cursor = table.start();
            assert_eq!(table.next(rt, owner, &mut cursor), Some((a.value, Value::TRUE)));
            assert!(table.delete(rt, owner, query));
            // b shifted back into the deleted key's bucket; the vacancy is the bucket that
            // now ends the key's probe.
            let vacancy = table.probe(rt, query).err().expect("a deleted key is absent");
            assert_ne!(vacancy, live_hint.slot);
            assert_eq!(table.slots.borrow()[vacancy], EMPTY);
            let vacant_hint = table.hint.get();
            assert_eq!(table.get(rt, b), Some(Value::FALSE));
            table.set(rt, owner, query, Value::NONE).unwrap();
            assert_eq!(table.next(rt, owner, &mut cursor), Some((b.value, Value::FALSE)));
            assert_eq!(table.next(rt, owner, &mut cursor), Some((query.value, Value::NONE)));
            assert_eq!(table.len(), 2);

            // Model the allocator recycling the query's address as b. Neither the old
            // hit nor the old vacancy may bypass b's own probe in the new epoch.
            rt.heap_mut().collect_young();
            for stale in [live_hint, vacant_hint] {
                table.hint.set(super::Hint { bits: b.value.to_bits(), ..stale });
                assert_eq!(table.get(rt, b), Some(Value::FALSE));
            }
        });
    }

    #[test]
    fn the_published_hint_position_names_the_last_found_or_added_live_entry() {
        let mut vm = crate::Interpreter::new(Default::default()).expect("interpreter");
        let rt = &mut vm.main_context_mut().rt;
        let ty = super::super::private_type(rt, &super::super::TABLE_TYPE).expect("table type");
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, super::native::alloc(rt, ty, Table::default()).unwrap());
            let owner = roots[0];
            let table = super::of(&owner);
            // What a trace reads at `HINT_POS_OFFSET` from the table's header.
            // SAFETY: the offset lies inside the live table's native payload.
            let published = || unsafe {
                (owner.addr() as *const u8).add(Table::HINT_POS_OFFSET as usize).cast::<u32>().read_unaligned()
            };
            assert_eq!(table.hinted_key(), None);
            assert_eq!(published(), EMPTY);
            for n in 0..20 {
                let k = Key::fast(rt, Value::int(n).unwrap()).unwrap();
                table.set(rt, owner, k, Value::TRUE).unwrap();
                assert_eq!(table.hinted_key(), Some(Value::int(n).unwrap()));
                assert_eq!(published(), n as u32, "the appended entry's position");
            }
            let five = Key::fast(rt, Value::int(5).unwrap()).unwrap();
            assert_eq!(table.get(rt, five), Some(Value::TRUE));
            assert_eq!((table.hinted_key(), published()), (Some(Value::int(5).unwrap()), 5));
            // Deleting any key leaves no hinted entry.
            let seven = Key::fast(rt, Value::int(7).unwrap()).unwrap();
            assert!(table.delete(rt, owner, seven));
            assert_eq!((table.hinted_key(), published()), (None, EMPTY));
            table.clear(rt, owner);
            assert_eq!((table.hinted_key(), published()), (None, EMPTY));
        });
    }

    #[test]
    fn fresh_string_equal_to_the_hinted_key_takes_its_hash_unhashed() {
        let mut vm = crate::Interpreter::new(Default::default()).expect("interpreter");
        let rt = &mut vm.main_context_mut().rt;
        let ty = super::super::private_type(rt, &super::super::TABLE_TYPE).expect("table type");
        let spellings = ["80x", "81x", "a key longer than sixteen bytes", "wide \u{4e2d}\u{6587}"];
        abi::rooted(rt, 1 + 2 * spellings.len(), |rt, roots| {
            roots.set(0, super::native::alloc(rt, ty, Table::default()).unwrap());
            let owner = roots[0];
            let table = super::of(&owner);
            // A fresh copy of a spelling for every query: never the stored object.
            fn fresh(rt: &mut super::Rt, roots: &mut abi::RootSlots<'_>, spelling: &str, at: usize) -> Value {
                roots.set(at, super::string::from_str(rt, spelling).unwrap());
                let text = super::Gc::<super::Str>::exact(roots[at]).unwrap();
                assert_eq!(super::string::cached_hash(text), None, "a fresh string is unhashed");
                roots[at]
            }
            for (i, _) in spellings.iter().enumerate() {
                let stored = fresh(rt, roots, spellings[i], 1 + i);
                let key = table.key(rt, stored);
                table.set(rt, owner, key, Value::int(i as i64).unwrap()).unwrap();
            }
            for round in 0..3 {
                for (i, _) in spellings.iter().enumerate() {
                    // The hint names the previous spelling: this query is hashed and found.
                    let query = fresh(rt, roots, spellings[i], 1 + spellings.len() + i);
                    let key = table.key_fast(rt, query).unwrap();
                    let text = super::Gc::<super::Str>::exact(query).unwrap();
                    assert_eq!(super::string::cached_hash(text), Some(key.hash as i64));
                    assert_eq!(table.get(rt, key), Some(Value::int(i as i64).unwrap()), "round {round}");
                    // Now the hint names it: a second fresh copy takes the stored hash unhashed.
                    let again = fresh(rt, roots, spellings[i], 1 + spellings.len() + i);
                    let hinted = table.key_fast(rt, again).unwrap();
                    let text = super::Gc::<super::Str>::exact(again).unwrap();
                    assert_eq!(super::string::cached_hash(text), None, "the hint spared the hash");
                    assert_eq!(hinted.hash, key.hash);
                    assert_eq!(table.get(rt, hinted), Some(Value::int(i as i64).unwrap()));
                    assert!(table.has(rt, hinted));
                }
            }
            // A deleted key leaves the hint a vacancy: an equal fresh string misses.
            let query = fresh(rt, roots, spellings[1], 1 + spellings.len());
            let key = table.key(rt, query);
            assert!(table.delete(rt, owner, key));
            let again = fresh(rt, roots, spellings[1], 1 + spellings.len());
            let key = table.key(rt, again);
            assert_eq!(table.get(rt, key), None);
            assert_eq!(table.len(), spellings.len() - 1);
            // An unequal string of the hinted key's length is hashed and misses.
            let other = fresh(rt, roots, spellings[0], 1 + spellings.len());
            let key = table.key(rt, other);
            assert_eq!(table.get(rt, key), Some(Value::int(0).unwrap()));
            roots.set(1 + spellings.len(), super::string::from_str(rt, "80y").unwrap());
            let key = table.key(rt, roots[1 + spellings.len()]);
            assert_eq!(table.get(rt, key), None);
            assert_index_live(table);
        });
    }

    #[test]
    fn dropping_the_newest_entry_leaves_no_hole_and_cursors_see_the_next_one() {
        let mut vm = crate::Interpreter::new(Default::default()).expect("interpreter");
        let rt = &mut vm.main_context_mut().rt;
        let ty = super::super::private_type(rt, &super::super::TABLE_TYPE).expect("table type");
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, super::native::alloc(rt, ty, Table::default()).expect("table"));
            let owner = roots[0];
            let table = super::of(&owner);
            let key = |n| Key { value: Value::int(n).unwrap(), hash: n as u64 };
            for k in [key(1), key(2)] {
                table.set(rt, owner, k, k.value).unwrap();
            }
            let mut cursor = table.start();
            assert_eq!(table.next(rt, owner, &mut cursor), Some((key(1).value, key(1).value)));
            assert_eq!(table.next(rt, owner, &mut cursor), Some((key(2).value, key(2).value)));
            assert!(table.delete(rt, owner, key(2)));
            assert_eq!(table.entries.borrow().len(), 1);
            assert_index_live(table);
            // The position the cursor stands on now names the re-added key.
            table.set(rt, owner, key(2), Value::TRUE).unwrap();
            assert_eq!(table.next(rt, owner, &mut cursor), Some((key(2).value, Value::TRUE)));
            assert_eq!(table.next(rt, owner, &mut cursor), None);
            // Deleting the only entry resets the head for a fresh cursor.
            assert!(table.delete(rt, owner, key(2)));
            assert!(table.delete(rt, owner, key(1)));
            table.set(rt, owner, key(3), Value::FALSE).unwrap();
            assert_eq!(table.next(rt, owner, &mut table.start()), Some((key(3).value, Value::FALSE)));
        });
    }

    #[test]
    fn buffer_keeps_its_elements_across_inline_and_heap_capacities() {
        let mut buf = super::Buf::<u32, 4>::default();
        for value in 0..4 {
            buf.push(value);
        }
        assert_eq!((buf.capacity(), buf.heap_bytes()), (4, 0));
        for value in 4..40 {
            buf.push(value);
        }
        assert!(buf.capacity() >= 40 && buf.heap_bytes() >= 40 * 4);
        assert!(buf.iter().copied().eq(0..40));
        buf.retain(|value| value % 13 == 1);
        assert_eq!(&*buf, [1, 14, 27]);
        // Back inline: the allocation is given back and the elements stay.
        buf.set_capacity(0);
        assert_eq!((buf.capacity(), buf.heap_bytes(), &*buf), (4, 0, &[1, 14, 27][..]));
        buf.pop();
        buf.refill(7, 16);
        assert_eq!(&*buf, [7; 16]);
        buf.refill(9, 3);
        assert_eq!((buf.capacity(), &*buf), (4, &[9; 3][..]));
        buf.reset();
        assert!(buf.is_empty() && buf.capacity() == 4);
        buf.refill(5, 64);
        buf.reset();
        assert_eq!((buf.len(), buf.capacity(), buf.heap_bytes()), (0, 0, 0));
    }

    #[test]
    fn cursor_builds_the_index_only_when_it_encounters_a_hole() {
        let table = Table::default();
        for (seq, key) in [Value::TRUE, Value::UNBOUND, Value::FALSE].into_iter().enumerate() {
            table.entries.borrow_mut().push(Entry { key, value: Cell::new(key), hash: 0, seq: seq as u64 });
        }
        table.count.set(3);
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
