//! Open-addressed mutable sets and immutable, hash-cached frozensets.

use core::cell::Cell;
use core::mem::MaybeUninit;
use core::ptr::{NonNull, null_mut};

use abi::{GcHeader, ObjKind, Value};
use gc::Tracer;

use crate::compare;
use crate::container::{self, Consumed, GeneratorSink, SinkStep};
use crate::dict::{self, Dict, container_hash};
use crate::{
    BuiltinType, ErrArg, Exc, Gc, HeapObject, InstanceLayout, PyResult, Rt, Type, ValueCell,
};

mod methods;

#[derive(Clone, Copy)]
#[repr(C)]
struct Entry {
    hash: i64,
    key: Value,
}

#[repr(C)]
struct Table {
    entries: Cell<*mut Entry>,
    cap: Cell<usize>,
    used: Cell<usize>,
    filled: Cell<usize>,
    mutations: Cell<u64>,
    finger: Cell<usize>,
}

impl Table {
    const fn entry(&self, index: usize) -> Entry {
        // SAFETY: all buckets below cap are initialized, and the copy outlives no buffer borrow.
        unsafe { self.entries.get().add(index).read() }
    }

    fn trace(&self, tracer: &mut Tracer) {
        tracer.buffer(self.entries.get());
        let range = tracer.item_range(self.cap.get());
        if range.len() < 2 * gc::SKIP_BLOCK {
            for index in range {
                let key = self.entry(index).key;
                if !key.is_unbound() && !key.is_missing() {
                    tracer.value(key);
                }
            }
            return;
        }
        // SAFETY: every bucket below `cap` is an initialized two-word entry (hash, key).
        let entries = unsafe {
            core::slice::from_raw_parts(
                self.entries.get().cast::<[Value; 2]>().add(range.start),
                range.len(),
            )
        };
        // A block of buckets holding only immediate keys (ints, floats, empty and deleted
        // buckets) reports nothing: tested whole first.
        for block in entries.chunks(gc::SKIP_BLOCK) {
            // A block starting with a heap key is reported without the test.
            if block[0][1].is_heap() || gc::any_heap_in::<2, 1>(block) {
                for &[_, key] in block {
                    if !key.is_unbound() && !key.is_missing() {
                        tracer.value(key);
                    }
                }
            }
        }
    }
}

/// The mutable set storage family.
#[repr(C)]
pub struct Set {
    header: GcHeader,
    table: Table,
}

// SAFETY: C layout, zero-valid cells, traced table and its heap buffer.
unsafe impl HeapObject for Set {
    const KIND: ObjKind = ObjKind::Set;
    fn trace(&self, tracer: &mut Tracer) {
        self.table.trace(tracer);
    }
}

/// The immutable set storage family with an order-independent cached hash.
#[repr(C)]
pub struct FrozenSet {
    header: GcHeader,
    table: Table,
    hash: Cell<i64>,
    hashed: Cell<bool>,
}

impl FrozenSet {
    /// Byte offset of `hashed`, cleared at heap-image capture (ADR 0213).
    pub(crate) const HASHED_OFFSET: usize = core::mem::offset_of!(Self, hashed);
}

// SAFETY: C layout, zero-valid cells, traced table and its heap buffer.
unsafe impl HeapObject for FrozenSet {
    const KIND: ObjKind = ObjKind::FrozenSet;
    fn trace(&self, tracer: &mut Tracer) {
        self.table.trace(tracer);
    }
}

impl Set {
    /// Byte offset of the bucket array pointer, for JIT field loads.
    pub const ENTRIES_OFFSET: usize = core::mem::offset_of!(Self, table.entries);
    /// Byte offset of the bucket capacity (zero or a power of two).
    pub const CAP_OFFSET: usize = core::mem::offset_of!(Self, table.cap);
    /// Byte offset of the element count (`len(set)`), for JIT field loads.
    pub const USED_OFFSET: usize = core::mem::offset_of!(Self, table.used);
    /// Byte offset of the occupied bucket count, including dummies.
    pub const FILLED_OFFSET: usize = core::mem::offset_of!(Self, table.filled);
    /// Byte offset of the mutation counter used by reentrant lookups.
    pub const MUTATIONS_OFFSET: usize = core::mem::offset_of!(Self, table.mutations);
}

const _: () = {
    assert!(core::mem::offset_of!(Set, table) == core::mem::offset_of!(FrozenSet, table));
    // The bucket layout uses a fixed-width hash and NaN-boxed key even on wasm32.
    assert!(size_of::<Entry>() == 16);
    assert!(core::mem::offset_of!(Entry, hash) == 0);
    assert!(core::mem::offset_of!(Entry, key) == 8);
};

impl FrozenSet {
    /// Byte offset of the element count (`len(frozenset)`), for JIT field loads.
    pub const USED_OFFSET: usize = core::mem::offset_of!(Self, table.used);
}

#[derive(Clone, Copy)]
enum SetRef {
    Mutable(Gc<Set>),
    Frozen(Gc<FrozenSet>),
}

impl SetRef {
    #[inline]
    fn downcast(value: Value) -> Option<Self> {
        Gc::<Set>::downcast(value)
            .map(Self::Mutable)
            .or_else(|| Gc::<FrozenSet>::downcast(value).map(Self::Frozen))
    }

    #[inline]
    fn table(&self) -> &Table {
        match self {
            Self::Mutable(s) => &s.table,
            Self::Frozen(s) => &s.table,
        }
    }

    fn value(self, rt: &Rt) -> Value {
        match self {
            Self::Mutable(s) => s.value(rt),
            Self::Frozen(s) => s.value(rt),
        }
    }

    /// Replacing the buffer invalidates any remembered bucket positions, including when
    /// all keys in the new table are immediate: the buffer itself is a new heap edge.
    fn install_table(
        self,
        rt: &Rt,
        entries: NonNull<Entry>,
        cap: usize,
        used: usize,
        filled: usize,
    ) {
        let table = self.table();
        table.entries.set(entries.as_ptr());
        table.cap.set(cap);
        table.used.set(used);
        table.filled.set(filled);
        table.mutations.set(table.mutations.get().wrapping_add(1));
        self.barrier(rt);
    }

    fn barrier(self, rt: &Rt) {
        match self {
            Self::Mutable(s) => rt.barrier(s),
            Self::Frozen(s) => rt.barrier(s),
        }
    }
}

/// Additional adjacent buckets per linear run when the run fits before the end of the table.
pub const PROBE_LINEAR: usize = 9;
/// Shift of the remaining hash bits before each non-linear step.
pub const PROBE_SHIFT: usize = 5;
/// Multiplier of the preceding run's base bucket in a non-linear step.
pub const PROBE_MULTIPLIER: usize = 5;

struct Probe {
    slot: usize,
    base: usize,
    perturb: u64,
    mask: usize,
    linear: usize,
}

impl Probe {
    const fn new(hash: i64, cap: usize) -> Self {
        let mask = cap - 1;
        let slot = hash as usize & mask;
        Self {
            slot,
            base: slot,
            perturb: hash as u64,
            mask,
            linear: if slot + PROBE_LINEAR <= mask {
                PROBE_LINEAR
            } else {
                0
            },
        }
    }

    const fn advance(&mut self) {
        if self.linear != 0 {
            self.slot += 1;
            self.linear -= 1;
            return;
        }
        self.perturb >>= PROBE_SHIFT;
        // The perturb recurrence uses the start of the preceding linear run, not its last bucket.
        self.slot = self
            .base
            .wrapping_mul(PROBE_MULTIPLIER)
            .wrapping_add(1)
            .wrapping_add(self.perturb as usize)
            & self.mask;
        self.base = self.slot;
        self.linear = if self.slot + PROBE_LINEAR <= self.mask {
            PROBE_LINEAR
        } else {
            0
        };
    }
}

#[derive(Clone, Copy)]
enum Location {
    Found(usize),
    Vacant(usize),
    Empty,
}

fn locate(rt: &mut Rt, set: SetRef, key: Value, hash: i64) -> PyResult<Location> {
    'restart: loop {
        let table = set.table();
        if table.cap.get() == 0 {
            return Ok(Location::Empty);
        }
        let epoch = table.mutations.get();
        let mut probe = Probe::new(hash, table.cap.get());
        let mut vacant = None;
        loop {
            let entry = table.entry(probe.slot);
            if entry.key.is_unbound() {
                return Ok(Location::Vacant(vacant.unwrap_or(probe.slot)));
            }
            if entry.key.is_missing() {
                // The first dummy on the probe path receives an insertion, as in CPython: a
                // later one would leave the key behind more dummies for every future lookup.
                vacant.get_or_insert(probe.slot);
            } else if entry.key == key {
                return Ok(Location::Found(probe.slot));
            } else if entry.hash == hash {
                let equal = if dict::is_fast_key(key)
                    && let Some(equal) = dict::fast_key_eq(entry.key, key)
                {
                    equal
                } else {
                    let equal = compare::eq(rt, entry.key, key)?;
                    if table.mutations.get() != epoch {
                        continue 'restart;
                    }
                    equal
                };
                if equal {
                    return Ok(Location::Found(probe.slot));
                }
            }
            probe.advance();
        }
    }
}

fn store(rt: &Rt, set: SetRef, index: usize, entry: Entry) {
    let table = set.table();
    // SAFETY: caller reserves this initialized bucket, no callback occurs before the barrier.
    unsafe { table.entries.get().add(index).write(entry) };
    if entry.key.is_heap() {
        let cap = table.cap.get();
        match set {
            SetRef::Mutable(s) => rt.barrier_range(s, cap, index..index + 1),
            SetRef::Frozen(s) => rt.barrier_range(s, cap, index..index + 1),
        }
    }
}

/// Clones every bucket (including dummies) in one copy and remembers the new table once.
fn clone_table(rt: &mut Rt, target: SetRef, source: &Table) -> PyResult<()> {
    let cap = source.cap.get();
    if cap != 0 {
        let fresh = rt.heap_buffer::<Entry>(cap)?;
        // SAFETY: distinct buffers of `cap` buckets, all initialized in the source.
        // No Python or safepoint separates the copy and publication.
        unsafe { core::ptr::copy_nonoverlapping(source.entries.get(), fresh.as_ptr(), cap) };
        target.install_table(rt, fresh, cap, source.used.get(), source.filled.get());
    }
    Ok(())
}

fn resize(rt: &mut Rt, set: SetRef, cap: usize) -> PyResult<()> {
    let fresh = rt.heap_buffer::<Entry>(cap)?;
    for index in 0..cap {
        // SAFETY: initializes every bucket of the fresh buffer before publication.
        unsafe {
            fresh.as_ptr().add(index).write(Entry {
                hash: 0,
                key: Value::UNBOUND,
            });
        };
    }
    let table = set.table();
    let old_cap = table.cap.get();
    for index in 0..old_cap {
        let entry = table.entry(index);
        if entry.key.is_unbound() || entry.key.is_missing() {
            continue;
        }
        // SAFETY: the fresh buffer has `cap` initialised buckets and room for every entry.
        unsafe { place(fresh.as_ptr(), cap, entry) };
    }
    let used = table.used.get();
    set.install_table(rt, fresh, cap, used, used);
    Ok(())
}

/// Stores `entry` in the first empty bucket of its probe sequence (a table without
/// dummies on the way, or none that matter: the entry is known to be absent).
///
/// # Safety
/// `entries` holds `cap` initialised buckets, at least one of them empty, and nothing else
/// reads or writes them meanwhile.
const unsafe fn place(entries: *mut Entry, cap: usize, entry: Entry) {
    let mut probe = Probe::new(entry.hash, cap);
    loop {
        // SAFETY: the probe stays below `cap`.
        let bucket = unsafe { entries.add(probe.slot) };
        // SAFETY: as above; buckets are initialised.
        if unsafe { bucket.read() }.key.is_unbound() {
            // SAFETY: as above.
            unsafe { bucket.write(entry) };
            return;
        }
        probe.advance();
    }
}

/// Recomputes the stored hash of every element of the set or frozenset `object` under the
/// runtime's hash key and reinserts the elements, dropping dummies, for a heap image
/// restored in another process (ADR 0213); a frozenset's cached hash is forgotten.
///
/// # Errors
/// The exception of an element's `__hash__` (an image holds only elements hashed natively).
///
/// # Safety
/// `object` is a live set or frozenset.
pub(crate) unsafe fn image_rehash(rt: &mut Rt, object: NonNull<GcHeader>) -> PyResult<()> {
    // SAFETY: the caller guarantees a live set or frozenset.
    let set = unsafe {
        if object.as_ref().kind() == ObjKind::FrozenSet {
            let frozen = Gc::<FrozenSet>::from_header(object);
            frozen.hashed.set(false);
            SetRef::Frozen(frozen)
        } else {
            SetRef::Mutable(Gc::<Set>::from_header(object))
        }
    };
    let cap = set.table().cap.get();
    if cap == 0 {
        return Ok(());
    }
    // The elements stay in the table, reachable, while their hashes are computed.
    let mut live = Vec::with_capacity(set.table().used.get());
    for index in 0..cap {
        let entry = set.table().entry(index);
        if !entry.key.is_unbound() && !entry.key.is_missing() {
            live.push(Entry {
                hash: crate::hashing::hash(rt, entry.key)?,
                key: entry.key,
            });
        }
    }
    let table = set.table();
    let entries = table.entries.get();
    for index in 0..cap {
        // SAFETY: `index < cap`; every live element is kept in `live` until placed below,
        // with no allocation in between.
        unsafe {
            entries.add(index).write(Entry {
                hash: 0,
                key: Value::UNBOUND,
            });
        }
    }
    for entry in live {
        // SAFETY: `cap` empty buckets for the `used < cap` elements.
        unsafe { place(entries, cap, entry) };
    }
    table.filled.set(table.used.get());
    set.barrier(rt);
    Ok(())
}

/// The largest table [`compact`] rebuilds in place through a stack copy of its entries.
pub const COMPACT_MAX: usize = 256;
/// Rebuild small tables when the number of dummies times this factor exceeds capacity.
pub const COMPACT_FACTOR: usize = 8;
/// Grow after an insertion into an empty slot if `filled * FILLED_FACTOR >= (cap - 1) * CAP_FACTOR`.
pub const FILLED_FACTOR: usize = 5;
/// The capacity's factor in the growth test.
pub const CAP_FACTOR: usize = 3;

/// Rebuilds a table in place once deleted slots dominate it: above an eighth of capacity for
/// small tables (through a stack copy, zero allocation) and at least half of capacity for
/// larger tables. Add/remove churn otherwise leaves dummies that every miss walks past until
/// the next resize; with this, lookups stay near one probe without running Python or
/// allocating on the GC heap (hashes are stored).
#[inline]
fn compact(rt: &Rt, set: SetRef) {
    let table = set.table();
    let cap = table.cap.get();
    let dummies = table.filled.get() - table.used.get();
    if cap <= COMPACT_MAX {
        if dummies * COMPACT_FACTOR > cap {
            rebuild_in_place(rt, set);
        }
    } else if dummies * 2 >= cap {
        rebuild_in_place_large(rt, set);
    }
}

/// [`compact`]'s rebuild of a table larger than [`COMPACT_MAX`] buckets whose dummies fill
/// at least half of the table.
#[cold]
#[inline(never)]
fn rebuild_in_place_large(rt: &Rt, set: SetRef) {
    let table = set.table();
    let cap = table.cap.get();
    let used = table.used.get();
    let mut live = Vec::<Entry>::new();
    if live.try_reserve_exact(used).is_err() {
        return;
    }
    let empty = Entry {
        hash: 0,
        key: Value::UNBOUND,
    };
    let mut has_heap_keys = false;
    let entries = table.entries.get();
    for index in 0..cap {
        // SAFETY: `index < cap` lies within the initialized bucket array.
        let entry = unsafe { entries.add(index).read() };
        if !entry.key.is_unbound() && !entry.key.is_missing() {
            live.push(entry);
            has_heap_keys |= entry.key.is_heap();
        }
        // SAFETY: `index < cap`; no GC allocation or safepoint runs before `live` is placed back.
        unsafe { entries.add(index).write(empty) };
    }
    let count = live.len();
    for entry in live {
        // SAFETY: `entries` now has `cap` empty buckets for at most `cap - 1` entries.
        unsafe { place(entries, cap, entry) };
    }
    table.filled.set(count);
    if has_heap_keys {
        // A live key may no longer occupy the card its insertion dirtied.
        set.barrier(rt);
    }
}

/// [`compact`]'s rebuild of a table of at most [`COMPACT_MAX`] buckets.
#[inline(never)]
fn rebuild_in_place(rt: &Rt, set: SetRef) {
    let table = set.table();
    let cap = table.cap.get();
    let empty = Entry {
        hash: 0,
        key: Value::UNBOUND,
    };
    // Only the first `count` are written and read (no 1 KiB of zeroes per rebuild).
    let mut live = [const { MaybeUninit::<Entry>::uninit() }; COMPACT_MAX];
    let mut count = 0;
    let mut has_heap_keys = false;
    let entries = table.entries.get();
    for index in 0..cap {
        let entry = table.entry(index);
        if !entry.key.is_unbound() && !entry.key.is_missing() {
            live[count].write(entry);
            count += 1;
            has_heap_keys |= entry.key.is_heap();
        }
        // SAFETY: `index < cap`; the live entries are kept in `live` (a stack root).
        unsafe { entries.add(index).write(empty) };
    }
    for slot in &live[..count] {
        // SAFETY: the first `count` slots were written above; the table now has `cap` empty
        // buckets for at most `cap - 1` entries.
        unsafe { place(entries, cap, slot.assume_init()) };
    }
    table.filled.set(count);
    if has_heap_keys {
        // A live key may no longer occupy the card its insertion dirtied.
        set.barrier(rt);
    }
}

fn add_hash(rt: &mut Rt, set: SetRef, key: Value, hash: i64) -> PyResult<()> {
    // Builtin numbers and exact strings probe without the re-entrant general loop.
    let fast = if dict::is_fast_key(key) {
        locate_fast(rt, set, key, hash)
    } else {
        None
    };
    let location = match fast {
        Some(location) => location,
        None => locate(rt, set, key, hash)?,
    };
    insert_located(rt, set, key, hash, location)
}

/// [`locate`] for an builtin number or exact string: `None` when a probed element with an
/// equal hash needs the general equality (which could run Python). Always inlined: the
/// interpreter's `set.add` and the JIT's set helpers spend most of their time in it.
#[inline(always)]
fn locate_fast(_rt: &Rt, set: SetRef, key: Value, hash: i64) -> Option<Location> {
    let table = set.table();
    let cap = table.cap.get();
    if cap == 0 {
        return Some(Location::Empty);
    }
    let entries = table.entries.get();
    let mut probe = Probe::new(hash, cap);
    let mut vacant = None;
    loop {
        // SAFETY: `probe.slot < cap` within this unchanged table's initialized buckets.
        let entry = unsafe { entries.add(probe.slot).read() };
        if entry.key.is_unbound() {
            return Some(Location::Vacant(vacant.unwrap_or(probe.slot)));
        }
        if entry.key.is_missing() {
            vacant.get_or_insert(probe.slot);
        } else if entry.key == key || (entry.hash == hash && dict::fast_key_eq(entry.key, key)?) {
            return Some(Location::Found(probe.slot));
        }
        probe.advance();
    }
}

/// Adds `key` at the place [`locate`] or [`locate_fast`] found for it (nothing when it is
/// already present), growing the table as `set.add` does. Inlined: an insertion that
/// neither allocates the first table nor grows it is a store and three counters.
#[inline(always)]
fn insert_located(
    rt: &mut Rt,
    set: SetRef,
    key: Value,
    hash: i64,
    vacant: Location,
) -> PyResult<()> {
    match vacant {
        Location::Found(_) => Ok(()),
        Location::Vacant(index) => insert_at(rt, set, index, key, hash),
        Location::Empty => insert_first(rt, set, key, hash),
    }
}

/// [`insert_located`] into a set without a table: allocates the first one.
#[cold]
#[inline(never)]
fn insert_first(rt: &mut Rt, set: SetRef, key: Value, hash: i64) -> PyResult<()> {
    resize(rt, set, 8)?;
    insert_at(rt, set, hash as usize & 7, key, hash)
}

/// Stores the absent `key` in bucket `index` (empty or a dummy) of the allocated table,
/// growing the table when it got too full.
#[inline(always)]
fn insert_at(rt: &mut Rt, set: SetRef, index: usize, key: Value, hash: i64) -> PyResult<()> {
    let table = set.table();
    let was_empty = table.entry(index).key.is_unbound();
    if was_empty {
        table.filled.set(table.filled.get() + 1);
    }
    store(rt, set, index, Entry { hash, key });
    table.used.set(table.used.get() + 1);
    table.mutations.set(table.mutations.get().wrapping_add(1));
    if was_empty && table.filled.get() * FILLED_FACTOR >= (table.cap.get() - 1) * CAP_FACTOR {
        return grow(rt, set);
    }
    Ok(())
}

/// Resizes a table that an insertion into an empty bucket made too full.
#[cold]
#[inline(never)]
fn grow(rt: &mut Rt, set: SetRef) -> PyResult<()> {
    // Insertion precedes rebuilding, and dummy reuse does not trigger a rebuild.
    // Both details affect the bucket positions an already-live iterator visits.
    let used = set.table().used.get();
    let factor = if used > 50_000 { 2 } else { 4 };
    let minimum = used
        .checked_mul(factor)
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    let mut cap = 8_usize;
    while cap <= minimum {
        cap = cap
            .checked_mul(2)
            .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    }
    resize(rt, set, cap)
}

fn remove_hash(rt: &mut Rt, set: SetRef, key: Value, hash: i64) -> PyResult<bool> {
    if let Location::Found(index) = locate(rt, set, key, hash)? {
        remove_index(rt, set, index);
        compact(rt, set);
        return Ok(true);
    }
    Ok(false)
}

fn remove_index(rt: &Rt, set: SetRef, index: usize) -> Value {
    let table = set.table();
    let old = table.entry(index).key;
    store(
        rt,
        set,
        index,
        Entry {
            hash: 0,
            key: Value::MISSING,
        },
    );
    table.used.set(table.used.get() - 1);
    table.mutations.set(table.mutations.get().wrapping_add(1));
    old
}

fn clear_table(set: SetRef) {
    let table = set.table();
    table.entries.set(null_mut());
    table.cap.set(0);
    table.used.set(0);
    table.filled.set(0);
    table.finger.set(0);
    table.mutations.set(table.mutations.get().wrapping_add(1));
}

/// Removes and returns an arbitrary element (`set.pop()`), resuming the scan at the finger.
fn pop_entry(rt: &mut Rt, set: SetRef) -> PyResult<Value> {
    let table = set.table();
    if table.used.get() == 0 {
        return Err(rt.raise(Exc::KeyError, "pop from an empty set"));
    }
    let mut index = table.finger.get() & (table.cap.get() - 1);
    loop {
        let key = table.entry(index).key;
        if !key.is_unbound() && !key.is_missing() {
            table.finger.set(index + 1);
            return Ok(remove_index(rt, set, index));
        }
        index = (index + 1) & (table.cap.get() - 1);
    }
}

/// The table of `value`, a set or frozenset (or subclass instance); `SystemError: bad
/// argument to internal function` otherwise, as the C API's `PyErr_BadInternalCall`.
fn any_set(rt: &mut Rt, value: Value) -> PyResult<SetRef> {
    SetRef::downcast(value)
        .ok_or_else(|| rt.raise(Exc::SystemError, "bad argument to internal function"))
}

/// The number of elements of a set or frozenset (or subclass instance); `None` otherwise.
#[inline]
pub fn len_any(value: Value) -> Option<usize> {
    SetRef::downcast(value).map(|set| set.table().used.get())
}

/// Adds `key` to the storage of a set or frozenset (`PySet_Add`), bypassing Python-level
/// methods.
pub fn add_any(rt: &mut Rt, set: Value, key: Value) -> PyResult<()> {
    let set = any_set(rt, set)?;
    let hash = container_hash(rt, key, "set element")?;
    add_hash(rt, set, key, hash)
}

/// Removes `key` if present (`PySet_Discard`); a set key is not retried as a frozenset.
pub fn discard(rt: &mut Rt, set: Gc<Set>, key: Value) -> PyResult<bool> {
    let hash = container_hash(rt, key, "set element")?;
    remove_hash(rt, SetRef::Mutable(set), key, hash)
}

/// `key in set` for a set or frozenset (`PySet_Contains`); a set key is not retried as a
/// frozenset.
pub fn contains_any(rt: &mut Rt, set: Value, key: Value) -> PyResult<bool> {
    let set = any_set(rt, set)?;
    if let Some(found) = contains_fast(rt, set, key) {
        return Ok(found);
    }
    let hash = container_hash(rt, key, "set element")?;
    Ok(matches!(locate(rt, set, key, hash)?, Location::Found(_)))
}

/// Removes and returns an arbitrary element (`PySet_Pop`); `KeyError` when empty.
pub fn pop(rt: &mut Rt, set: Gc<Set>) -> PyResult<Value> {
    pop_entry(rt, SetRef::Mutable(set))
}

/// Empties a set (`PySet_Clear`).
pub fn clear(_rt: &mut Rt, set: Gc<Set>) {
    clear_table(SetRef::Mutable(set));
}

/// The next live element of a set or frozenset after `cursor` and its stored hash
/// (`_PySet_NextEntry`): `cursor` becomes the slot index after the hit; `None` at the end
/// or for anything else.
pub fn next_entry(value: Value, cursor: &mut usize) -> Option<(Value, i64)> {
    let set = SetRef::downcast(value)?;
    let table = set.table();
    while *cursor < table.cap.get() {
        let entry = table.entry(*cursor);
        *cursor += 1;
        if !entry.key.is_unbound() && !entry.key.is_missing() {
            return Some((entry.key, entry.hash));
        }
    }
    None
}

fn allocate(rt: &mut Rt, ty: Gc<Type>) -> PyResult<SetRef> {
    if ty.layout().kind == Some(ObjKind::FrozenSet) {
        rt.alloc::<FrozenSet>(ty, size_of::<FrozenSet>())
            .map(SetRef::Frozen)
    } else {
        rt.alloc::<Set>(ty, size_of::<Set>()).map(SetRef::Mutable)
    }
}

/// Registers sets, frozensets and their iterator family.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<Set>();
    rt.register_kind::<FrozenSet>();
    rt.register_kind::<SetIter>();
    for (id, size, methods) in [
        (BuiltinType::Set, size_of::<Set>(), methods::SET_METHODS),
        (
            BuiltinType::FrozenSet,
            size_of::<FrozenSet>(),
            methods::FROZEN_METHODS,
        ),
        (
            BuiltinType::SetIterator,
            size_of::<SetIter>(),
            methods::ITER_METHODS,
        ),
    ] {
        rt.set_builtin_layout(
            id,
            InstanceLayout {
                basic_size: size as u32,
                ..InstanceLayout::family(id.spec().kind)
            },
        );
        rt.set_builtin_methods(id, methods);
    }
    Ok(())
}

/// Creates an empty exact mutable set.
pub fn new(rt: &mut Rt) -> PyResult<Value> {
    Ok({
        let mapping_arg_0 = rt.ty(BuiltinType::Set);
        allocate(rt, mapping_arg_0)
    }?
    .value(rt))
}

/// Adds a hashable value, preserving an existing equal object's identity.
pub fn add(rt: &mut Rt, set: Gc<Set>, value: Value) -> PyResult<()> {
    let hash = container_hash(rt, value, "set element")?;
    add_hash(rt, SetRef::Mutable(set), value, hash)
}

/// Adds all elements of an iterable, using cached hashes for exact builtin containers.
pub fn update(rt: &mut Rt, target: Gc<Set>, source: Value) -> PyResult<()> {
    iterable_into(rt, SetRef::Mutable(target), source)
}

fn iterable_into(rt: &mut Rt, target: SetRef, source: Value) -> PyResult<()> {
    if let Some(source_dict) = Gc::<Dict>::exact(source) {
        let mut cursor = 0;
        while let Some((key, hash)) = dict::next_key_hash(rt, source_dict, &mut cursor) {
            add_hash(rt, target, key, hash)?;
        }
        return Ok(());
    }
    if let Some(source_set) = SetRef::downcast(source) {
        if source == target.value(rt) {
            return Ok(());
        }
        if target.table().used.get() == 0 {
            return clone_table(rt, target, source_set.table());
        }
        let mut index = 0;
        while index < source_set.table().cap.get() {
            let entry = source_set.table().entry(index);
            index += 1;
            if entry.key.is_unbound() || entry.key.is_missing() {
                continue;
            }
            add_hash(rt, target, entry.key, entry.hash)?;
        }
        return Ok(());
    }
    let iterator = container::iter(rt, source)?;
    // A generator runs in one driver activation while its elements hash and compare without
    // Python; a declined element is added by the general protocol, then the generator resumes.
    loop {
        match container::consume(rt, iterator, &mut SetSink(target)) {
            None => break,
            Some(Ok(Consumed::Exhausted | Consumed::Stopped)) => return Ok(()),
            Some(Ok(Consumed::Declined(key))) => {
                let hash = container_hash(rt, key, "set element")?;
                add_hash(rt, target, key, hash)?;
            }
            Some(Err(raised)) => return Err(raised),
        }
    }
    while let Some(key) = container::next(rt, iterator)? {
        let hash = container_hash(rt, key, "set element")?;
        add_hash(rt, target, key, hash)?;
    }
    Ok(())
}

/// The [`GeneratorSink`] that adds a generator's elements to a set or frozenset under
/// construction: immediate numbers and exact strings whose probe needs no Python.
struct SetSink(SetRef);

impl GeneratorSink for SetSink {
    fn accept(&mut self, rt: &mut Rt, key: Value) -> PyResult<SinkStep> {
        let Some(hash) = dict::fast_key_hash(rt, key) else {
            return Ok(SinkStep::Decline);
        };
        let Some(location) = locate_fast(rt, self.0, key, hash) else {
            return Ok(SinkStep::Decline);
        };
        insert_located(rt, self.0, key, hash, location)?;
        Ok(SinkStep::Next)
    }
}

fn as_frozen(rt: &mut Rt, source: Value) -> PyResult<Value> {
    let frozen = {
        let mapping_arg_0 = rt.ty(BuiltinType::FrozenSet);
        allocate(rt, mapping_arg_0)
    }?;
    iterable_into(rt, frozen, source)?;
    Ok(frozen.value(rt))
}

fn search_key(rt: &mut Rt, key: Value) -> PyResult<(Value, i64)> {
    match container_hash(rt, key, "set element") {
        Ok(hash) => Ok((key, hash)),
        Err(_) if Gc::<Set>::downcast(key).is_some() && rt.catch(Exc::TypeError) => {
            let frozen = as_frozen(rt, key)?;
            let hash = frozen_hash(Gc::<FrozenSet>::downcast(frozen).expect("new frozenset"));
            Ok((frozen, hash))
        }
        Err(error) => Err(error),
    }
}

fn contains(rt: &mut Rt, set: SetRef, key: Value) -> PyResult<bool> {
    if let Some(found) = contains_fast(rt, set, key) {
        return Ok(found);
    }
    let (key, hash) = search_key(rt, key)?;
    Ok(matches!(locate(rt, set, key, hash)?, Location::Found(_)))
}

/// Membership of an builtin number or exact string without Python callbacks: `None` when
/// the key or a candidate with an equal hash needs the general protocol.
#[inline]
fn contains_fast(rt: &Rt, set: SetRef, key: Value) -> Option<bool> {
    let hash = dict::fast_key_hash(rt, key)?;
    let table = set.table();
    let cap = table.cap.get();
    if cap == 0 {
        return Some(false);
    }
    let entries = table.entries.get();
    let mut probe = Probe::new(hash, cap);
    loop {
        // SAFETY: `probe.slot < cap` within this unchanged table's initialized buckets.
        let entry = unsafe { entries.add(probe.slot).read() };
        if entry.key.is_unbound() {
            return Some(false);
        }
        if entry.key == key {
            return Some(true);
        }
        if !entry.key.is_missing() && entry.hash == hash && dict::fast_key_eq(entry.key, key)? {
            return Some(true);
        }
        probe.advance();
    }
}

/// `key in container` decided by the first slot of the probe sequence alone, for
/// interpreter leaf paths (no call, no allocation, no panic branch).
///
/// `container` must be an exact `set` or `frozenset` and `key` an immediate int or an exact
/// `str` with a cached hash; `Some(true)` when the first slot holds an identical (or
/// int-equal) key, `Some(false)` when it is empty, `None` otherwise (collision, deleted
/// slot, other types): take the general path.
#[inline(always)]
pub fn probe_first(rt: &Rt, container: Value, key: Value) -> Option<bool> {
    let ty = rt.type_of(container);
    // SAFETY: a value exists only after bootstrap, which allocates every builtin type (the
    // unchecked reads keep this path free of the bootstrap check's outlined panic).
    let (set_type, frozen_type) = unsafe {
        (
            rt.ty_unchecked(BuiltinType::Set),
            rt.ty_unchecked(BuiltinType::FrozenSet),
        )
    };
    let set = if ty == set_type {
        SetRef::Mutable(Gc::<Set>::downcast(container)?)
    } else if ty == frozen_type {
        SetRef::Frozen(Gc::<FrozenSet>::downcast(container)?)
    } else {
        return None;
    };
    let hash = dict::first_probe_hash(key)?;
    let table = set.table();
    let cap = table.cap.get();
    if cap == 0 {
        return Some(false);
    }
    let entry = table.entry(hash as usize & (cap - 1));
    if entry.key.is_unbound() {
        return Some(false);
    }
    let stored = entry.key;
    (stored == key || (stored.is_int_or_bool() && key.is_int_or_bool() && stored.int_eq(key)))
        .then_some(true)
}

/// The layout seen by the trace recorder when an immediate int or cached string probes a set.
pub struct FirstProbe {
    /// The allocated bucket count, a power of two.
    pub cap: usize,
    /// An insertion at this empty bucket would not grow the table.
    pub can_insert: bool,
    /// Removal of this identical key would not compact the table.
    pub can_remove: bool,
}

/// The mutation paths available at an exact set's first bucket without growth or compaction.
/// The caller checks the receiver's exact type. No pointer into the table escapes.
pub fn first_probe_layout(container: Value, key: Value) -> Option<FirstProbe> {
    if !key.is_int() && !key.is_str() {
        return None;
    }
    let hash = dict::first_probe_hash(key)?;
    let set = Gc::<Set>::downcast(container)?;
    let table = &set.table;
    let cap = table.cap.get();
    if cap == 0 {
        return None;
    }
    let stored = table.entry(Probe::new(hash, cap).slot).key;
    let filled = table.filled.get();
    let used = table.used.get();
    Some(FirstProbe {
        cap,
        can_insert: stored.is_unbound() && (filled + 1) * FILLED_FACTOR < (cap - 1) * CAP_FACTOR,
        can_remove: stored == key
            && (cap > COMPACT_MAX || (filled - used + 1) * COMPACT_FACTOR <= cap),
    })
}

/// Maximum number of buckets emitted by a trace lookup. A linear run can never be
/// exhausted within this prefix.
const JIT_PROBES: usize = 4;
const _: () = assert!(JIT_PROBES <= PROBE_LINEAR);

/// A chained probe that did not decide membership and can be skipped without equality.
#[derive(Clone, Copy)]
pub struct ProbeAdvance {
    /// Check the dummy marker rather than looking for a different hash.
    pub dummy: bool,
    /// The next slot is adjacent; otherwise take a perturb step.
    pub linear: bool,
}

/// A prefix of the probe sequence that proves membership/absence without Python equality.
pub enum MembershipProbe {
    /// No bucket array has been allocated.
    Empty,
    /// Skip these buckets in order, then test the decisive bucket.
    Buckets([Option<ProbeAdvance>; JIT_PROBES - 1]),
}

/// The exact set's or frozenset's observed probe prefix for an immediate int or a
/// cached exact str.
///
/// The caller guards the container type and `found` is the interpreter
/// outcome. A live same-hash key with different bits must use the equality path.
pub fn membership_probe(container: Value, key: Value, found: bool) -> Option<MembershipProbe> {
    if !key.is_int() && !key.is_str() {
        return None;
    }
    let hash = dict::first_probe_hash(key)?;
    let set = SetRef::downcast(container)?;
    let table = set.table();
    let cap = table.cap.get();
    if cap == 0 {
        return (!found).then_some(MembershipProbe::Empty);
    }
    let mut probe = Probe::new(hash, cap);
    let mut steps = [None; JIT_PROBES - 1];
    for i in 0..JIT_PROBES {
        let entry = table.entry(probe.slot);
        if entry.key.is_unbound() || entry.key == key {
            return ((entry.key == key) == found).then_some(MembershipProbe::Buckets(steps));
        }
        let step = steps.get_mut(i)?;
        let same_hash = entry.hash == hash;
        if same_hash && !entry.key.is_missing() {
            return None;
        }
        *step = Some(ProbeAdvance {
            dummy: same_hash,
            linear: probe.linear != 0,
        });
        probe.advance();
    }
    None
}

/// `key in container` for an exact `set` or `frozenset`, without allocating or running Python.
///
/// `key in container` for an exact `set` or `frozenset` and an immediate number or exact
/// `str` key, with no allocation and no Python: `None` is a guard miss (another container or
/// key type, or a candidate with an equal hash that needs the general protocol).
///
/// The interpreter's `in` handlers call it inline before the generic path.
#[inline]
pub fn lookup_fast(rt: &Rt, container: Value, key: Value) -> Option<bool> {
    let set = if rt.is_exact(container, BuiltinType::Set) {
        SetRef::Mutable(Gc::<Set>::downcast(container)?)
    } else if rt.is_exact(container, BuiltinType::FrozenSet) {
        SetRef::Frozen(Gc::<FrozenSet>::downcast(container)?)
    } else {
        return None;
    };
    contains_fast(rt, set, key)
}

/// [`lookup_fast`] for a `container` whose exact `set` or `frozenset` type the caller checked.
///
/// The check is a trace's type guard. `None` for another key type or a candidate with an equal
/// hash that needs the general protocol.
#[inline]
pub fn contains_known(rt: &Rt, container: Value, key: Value) -> Option<bool> {
    let set = SetRef::downcast(container)?;
    if key.is_int_or_bool() {
        return contains_int(set.table(), key);
    }
    contains_fast(rt, set, key)
}

/// [`contains_known`] for an immediate int or bool `key` (the caller checked): the probe loop
/// alone, no runtime needed.
#[inline]
pub fn contains_known_int(container: Value, key: Value) -> Option<bool> {
    contains_int(SetRef::downcast(container)?.table(), key)
}

/// `key in container` for an immediate int or bool `key` when its first probe decides it.
///
/// That is an identical key, an empty slot, or an empty table; `None` for
/// anything else (a collision, another container): ask [`contains_known_int`]. No call.
#[inline(always)]
pub fn contains_int_first(container: Value, key: Value) -> Option<bool> {
    let table = SetRef::downcast(container)?;
    let table = table.table();
    let cap = table.cap.get();
    if cap == 0 {
        return Some(false);
    }
    let hash = crate::hashing::reserve(key.as_int());
    let first = table.entry(hash as usize & (cap - 1)).key;
    if first == key {
        return Some(true);
    }
    first.is_unbound().then_some(false)
}

/// [`contains_fast`] for an immediate int or bool key, without the str hashing path (and the
/// register saves it costs every call): the first slot decides an identical key or an empty
/// slot inline, [`contains_int_probe`] the rest.
#[inline(always)]
fn contains_int(table: &Table, key: Value) -> Option<bool> {
    let cap = table.cap.get();
    if cap == 0 {
        return Some(false);
    }
    let hash = crate::hashing::reserve(key.as_int());
    let first = table.entry(hash as usize & (cap - 1)).key;
    if first == key {
        return Some(true);
    }
    if first.is_unbound() {
        return Some(false);
    }
    contains_int_probe(table, key, hash)
}

/// The whole probe sequence of [`contains_int`] (`table` allocated, `hash` the key's).
#[inline(never)]
fn contains_int_probe(table: &Table, key: Value, hash: i64) -> Option<bool> {
    let cap = table.cap.get();
    let entries = table.entries.get();
    let mut probe = Probe::new(hash, cap);
    loop {
        // SAFETY: `probe.slot < cap` within this unchanged table's initialized buckets.
        let entry = unsafe { entries.add(probe.slot).read() };
        if entry.key == key {
            return Some(true);
        }
        if entry.key.is_unbound() {
            return Some(false);
        }
        let candidate = entry.key;
        if !candidate.is_missing() && entry.hash == hash {
            // An equal int or float matches; an exact str or a canonical big int never
            // equals an immediate int; anything else compares in Python.
            if candidate.is_int_or_bool() {
                if candidate.int_eq(key) {
                    return Some(true);
                }
            } else if candidate.is_float() {
                if candidate.as_f64() == key.as_int() as f64 {
                    return Some(true);
                }
            } else if !candidate.is_str() && !candidate.is_bigint() {
                return None;
            }
        }
        probe.advance();
    }
}

/// `set.add(key)` with one probe when no Python hashes or compares `key`.
///
/// That is an immediate number or exact str. `None` when it would (nothing added), else the insertion's outcome (growing
/// the table may raise `MemoryError`).
#[inline]
pub fn add_fast(rt: &mut Rt, set: Gc<Set>, key: Value) -> Option<PyResult<()>> {
    let set = SetRef::Mutable(set);
    let hash = dict::fast_key_hash(rt, key)?;
    let location = locate_fast(rt, set, key, hash)?;
    Some(insert_located(rt, set, key, hash, location))
}

/// `set.discard(key)` with one probe when no Python hashes or compares `key`: whether it was
/// present (and is removed now), `None` when the probe needs Python (nothing changed).
#[inline]
pub fn remove_fast(rt: &Rt, set: Gc<Set>, key: Value) -> Option<bool> {
    let set = SetRef::Mutable(set);
    let hash = dict::fast_key_hash(rt, key)?;
    let Location::Found(index) = locate_fast(rt, set, key, hash)? else {
        return Some(false);
    };
    remove_index(rt, set, index);
    compact(rt, set);
    Some(true)
}

/// `item in container` for an exact `set` or `frozenset`: `None` when `container` is not one
/// (subclasses may override `__contains__`). The shared `in` operator uses it before the
/// slot call.
pub fn contains_exact(rt: &mut Rt, container: Value, item: Value) -> Option<PyResult<bool>> {
    let ty = rt.type_of(container);
    let set = if ty == rt.ty(BuiltinType::Set) {
        SetRef::Mutable(Gc::<Set>::downcast(container)?)
    } else if ty == rt.ty(BuiltinType::FrozenSet) {
        SetRef::Frozen(Gc::<FrozenSet>::downcast(container)?)
    } else {
        return None;
    };
    Some(contains(rt, set, item))
}

const fn shuffle(hash: u64) -> u64 {
    ((hash ^ 0x055b_4db3) ^ hash.wrapping_shl(16)).wrapping_mul(3_644_798_167)
}

/// CPython's `frozenset` hash of `count` distinct members with the given hashes (also the
/// `frozendict` hash, over its items).
pub(crate) fn frozenset_hash(hashes: impl Iterator<Item = i64>, count: usize) -> i64 {
    let mut hash = hashes.fold(0_u64, |hash, member| hash ^ shuffle(member as u64));
    hash ^= (count as u64 + 1).wrapping_mul(1_927_868_237);
    hash ^= (hash >> 11) ^ (hash >> 25);
    hash = hash.wrapping_mul(69_069).wrapping_add(907_133_923);
    if hash == u64::MAX {
        590_923_713
    } else {
        hash as i64
    }
}

fn frozen_hash(set: Gc<FrozenSet>) -> i64 {
    if set.hashed.get() {
        return set.hash.get();
    }
    let hashes = (0..set.table.cap.get()).filter_map(|index| {
        let entry = set.table.entry(index);
        (!entry.key.is_unbound() && !entry.key.is_missing()).then_some(entry.hash)
    });
    let hash = frozenset_hash(hashes, set.table.used.get());
    set.hash.set(hash);
    set.hashed.set(true);
    hash
}

/// Iterator over a set's open-addressing buckets.
#[repr(C)]
pub struct SetIter {
    header: GcHeader,
    set: ValueCell,
    size: Cell<usize>,
    cursor: Cell<usize>,
    remaining: Cell<isize>,
    failed: Cell<bool>,
}

// SAFETY: C layout, zero-valid cells and the only object edge is traced.
unsafe impl HeapObject for SetIter {
    const KIND: ObjKind = ObjKind::SetIter;
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.set.get());
    }
}

fn iterator(rt: &mut Rt, set: SetRef) -> PyResult<Value> {
    let it = rt.alloc::<SetIter>(rt.ty(BuiltinType::SetIterator), size_of::<SetIter>())?;
    it.set.set(rt, it, set.value(rt));
    it.size.set(set.table().used.get());
    it.remaining.set(it.size.get() as isize);
    Ok(it.value(rt))
}

/// The member count of `value` when it is an exact `set` or `frozenset`; `None` otherwise.
///
/// A subclass may override `__iter__`. [`copy_members`] then writes the members without an
/// iterator, as CPython's `list.extend` does for them.
#[inline]
pub fn exact_len(rt: &Rt, value: Value) -> Option<usize> {
    let set = SetRef::downcast(value)?;
    let ty = rt.type_of(value);
    (ty == rt.ty(BuiltinType::Set) || ty == rt.ty(BuiltinType::FrozenSet))
        .then(|| set.table().used.get())
}

/// Writes the members of the set or frozenset `value` to `out` in iteration order, at most
/// `room` of them, and returns how many it wrote.
///
/// # Safety
/// `value` is a set or frozenset ([`exact_len`]); `out` has room for `room` values and does
/// not overlap the set's table.
pub unsafe fn copy_members(value: Value, out: *mut Value, room: usize) -> usize {
    let Some(set) = SetRef::downcast(value) else {
        return 0;
    };
    let table = set.table();
    let mut written = 0;
    for index in 0..table.cap.get() {
        if written == room {
            break;
        }
        let key = table.entry(index).key;
        if !key.is_unbound() && !key.is_missing() {
            // SAFETY: caller contract: `written < room` values fit in `out`.
            unsafe { out.add(written).write(key) };
            written += 1;
        }
    }
    written
}

fn next_key(set: SetRef, cursor: &mut usize) -> Option<Value> {
    while *cursor < set.table().cap.get() {
        let key = set.table().entry(*cursor).key;
        *cursor += 1;
        if !key.is_unbound() && !key.is_missing() {
            return Some(key);
        }
    }
    None
}

/// Advances a set iterator, reporting size changes without retaining stale bucket pointers.
pub fn iter_next(rt: &mut Rt, it: Gc<SetIter>) -> PyResult<Option<Value>> {
    let Some(set) = SetRef::downcast(it.set.get()) else {
        return Ok(None);
    };
    if it.failed.get() || set.table().used.get() != it.size.get() {
        it.failed.set(true);
        return Err(rt.raise(Exc::RuntimeError, "Set changed size during iteration"));
    }
    let mut cursor = it.cursor.get();
    let key = next_key(set, &mut cursor);
    it.cursor.set(cursor);
    if let Some(key) = key {
        it.remaining.set(it.remaining.get() - 1);
        Ok(Some(key))
    } else {
        it.set.set_immediate(Value::NONE);
        Ok(None)
    }
}
