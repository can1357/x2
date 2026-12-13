//! [`Tracer`]: the sink a kind's trace function reports outgoing references to.

use core::hash::{BuildHasherDefault, Hasher};
use core::ops::Range;
use core::ptr::NonNull;
use std::collections::HashMap;
use std::collections::hash_map::Entry;

use abi::{GcHeader, Value};

use crate::heap::Liveness;

/// What a [`Tracer`] is collecting edges for.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TraceMode {
    /// Marking, and every other walk of the object graph (referents, finalization order).
    #[default]
    Mark,
    /// The cyclic-garbage census of an explicit `gc.collect()`, which ignores
    /// [`Tracer::borrowed`] references.
    Census,
    /// A read-only heap graph. Includes borrowed edges and looks through C-only blocks,
    /// without changing marking state or registering weak tables for a later sweep.
    Snapshot,
    /// The verifier's walk ([`Heap::verify`](crate::Heap::verify)): a trace function may leave
    /// out edges the collector reaches by a final rescan instead of a write barrier.
    Verify,
}

/// How a weak-key table (a JavaScript `WeakMap`) takes part in a collection.
///
/// Each of its values is reachable through the table only while the value's key is live by
/// some other path (an ephemeron); the table never keeps a key alive.
///
/// A trace function reports such a table with [`Tracer::ephemerons`] and leaves its keys
/// and values out. Once marking has drained, the collector calls `trace` once on every table
/// reported in this collection; it passes each entry that may need its value kept to
/// [`Tracer::ephemeron`], which reports the value now if the key is live and otherwise when
/// marking marks the key, so chains of keys reached only through other entries' values
/// settle without visiting a table twice. Before anything is freed it calls `sweep`, and
/// every entry whose key died must go: the slot of a dead key can hold a new object
/// afterwards.
///
/// Both run during collection with the restrictions of a [`TraceFn`](crate::TraceFn): no
/// allocation, no Python, no heap writes other than the table's own entries. The owner is
/// a live (marked or, in a minor collection, old) object of the kind that reported it.
pub struct EphemeronOps {
    /// Passes the entries whose values this collection may have to keep to
    /// [`Tracer::ephemeron`]: all of them, or in a minor collection at least those with a
    /// young key or value.
    pub trace: unsafe fn(NonNull<GcHeader>, &Liveness<'_>, &mut Tracer),
    /// Drops every entry whose key `liveness` reports dead.
    pub sweep: unsafe fn(NonNull<GcHeader>, &Liveness<'_>),
}

/// The values of settled weak-key entries waiting for one key: a key of several tables (an
/// instance with private names from more than one class) has several.
enum Waiting {
    One(Value),
    // Boxed to keep an entry at 16 bytes: a major can hold an entry per dead key.
    Many(Box<Vec<Value>>),
}

/// Waiting-entry capacity a collection keeps for the next one (about 100 KiB): enough for a
/// minor's short-lived weak keys without regrowing the table every collection.
const WAITING_KEPT: usize = 4096;

/// Hashes object addresses with one multiplication: objects are 16-byte aligned, so the
/// low four bits carry nothing; the high half of the product is folded into the low bits
/// that pick a bucket.
#[derive(Default)]
struct AddrHasher(u64);

impl Hasher for AddrHasher {
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(byte)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
    }

    fn write_usize(&mut self, value: usize) {
        self.0 = (self.0 ^ (value as u64 >> 4)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

/// Values (or table entries) a trace function tests together before reporting any: see
/// [`Tracer::items`] and [`any_heap_in`].
pub const SKIP_BLOCK: usize = 16;

/// Whether any of `values` is a heap value: one unsigned comparison each, combined without
/// branches, so the compiler vectorizes the test.
#[inline]
#[must_use]
pub fn any_heap(values: &[Value]) -> bool {
    values.iter().fold(false, |any, value| any | value.is_heap())
}

/// Whether any word from `FROM` on of the table entries `entries` (each `WORDS` words, for
/// example a hash word followed by a key and a value: `FROM` 1) is a heap value, tested as
/// [`any_heap`] does: a trace function skips a block of entries holding only immediates.
#[inline]
#[must_use]
pub fn any_heap_in<const WORDS: usize, const FROM: usize>(entries: &[[Value; WORDS]]) -> bool {
    entries.iter().fold(false, |any, entry| {
        entry[FROM..]
            .iter()
            .fold(any, |any, value| any | value.is_heap())
    })
}

/// How many values at the start of `values` are immediates, counted in whole blocks of
/// [`SKIP_BLOCK`]: [`Tracer::items`] skips them. Out of line, so containers of objects
/// carry no block test in their trace functions.
#[inline(never)]
fn immediate_blocks(values: &[Value]) -> usize {
    values
        .chunks_exact(SKIP_BLOCK)
        .take_while(|block| !any_heap(block))
        .count()
        * SKIP_BLOCK
}

/// Collects the outgoing references a [`TraceFn`](crate::TraceFn) reports.
///
/// The collector drains it as its gray stack. Tests of trace functions can drain it with
/// [`Tracer::pop`] to see exactly which edges were reported.
pub struct Tracer {
    /// Reported references not yet processed.
    pending: Vec<NonNull<GcHeader>>,
    /// What the edges are collected for.
    mode: TraceMode,
    /// Logical entries to visit. Only a remembered card narrows the full range.
    items: Range<usize>,
    /// The weak-key tables reported while marking, settled once it drains.
    ephemerons: Vec<(NonNull<GcHeader>, &'static EphemeronOps)>,
    /// How many of `ephemerons` this collection has settled.
    settled: usize,
    /// Values of settled entries whose keys were not live yet, by key address: marking
    /// reports them when it marks the key ([`Self::wake`]).
    waiting: HashMap<usize, Waiting, BuildHasherDefault<AddrHasher>>,
    /// Whether this major cycle's marking records [`Self::buffer_extent`] reports.
    record_extents: bool,
    /// `(header address, payload bytes)` of the buffers reported with
    /// [`Self::buffer_extent`] while recording: what their owners can still read.
    extents: Vec<(usize, usize)>,
    /// Last immutable shared owner reported during one uninterrupted mark walk.
    shared_owner: Option<NonNull<GcHeader>>,
    dedup_shared_owners: bool,
    /// Young leaves reported through roots not guaranteed to repeat (`Roots::stable_values`):
    /// they promote on this minor so their source may stop reporting them.
    pins: Vec<NonNull<GcHeader>>,
}

impl Default for Tracer {
    fn default() -> Self {
        Self::new()
    }
}

impl Tracer {
    /// An empty tracer.
    pub const fn new() -> Self {
        Self::with_mode(TraceMode::Mark)
    }

    /// Gives back mark-stack capacity above `kept` references once the stack is empty: a
    /// major collection's deepest marking (an import burst, a big tree) need not stay
    /// resident until the next one.
    pub(crate) fn trim(&mut self, kept: usize) {
        if self.pending.is_empty() {
            self.pending.shrink_to(kept);
        }
    }

    /// Bytes reserved for references not yet processed (the mark stack's capacity) and for
    /// weak-key entries waiting for their keys.
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.pending.capacity() * size_of::<NonNull<GcHeader>>()
            + self.waiting.capacity() * size_of::<(usize, Waiting)>()
    }

    const fn with_mode(mode: TraceMode) -> Self {
        Self {
            pending: Vec::new(),
            mode,
            items: 0..usize::MAX,
            ephemerons: Vec::new(),
            settled: 0,
            waiting: HashMap::with_hasher(BuildHasherDefault::new()),
            record_extents: false,
            extents: Vec::new(),
            shared_owner: None,
            dedup_shared_owners: false,
            pins: Vec::new(),
        }
    }

    /// An empty tracer for the cyclic-garbage census (`heap/cycles.rs`).
    pub(crate) const fn for_census() -> Self {
        Self::with_mode(TraceMode::Census)
    }

    pub(crate) const fn for_snapshot() -> Self {
        Self::with_mode(TraceMode::Snapshot)
    }

    /// An empty tracer for the verifier (`heap/verify.rs`).
    pub(crate) const fn for_verifier() -> Self {
        Self::with_mode(TraceMode::Verify)
    }

    /// Entries to visit in a list or hash table: all live slots on a full walk, or the
    /// remembered card clipped to today's extent if the container has since shrunk.
    #[inline]
    pub fn item_range(&self, len: usize) -> Range<usize> {
        self.items.start.min(len)..self.items.end.min(len)
    }

    /// Only this owner's visit is restricted. Children subsequently drained from the gray
    /// stack must always receive a full visit.
    pub(crate) fn with_item_range(&mut self, slots: Range<usize>, visit: impl FnOnce(&mut Self)) {
        self.items = slots;
        visit(self);
        self.items = 0..usize::MAX;
    }

    /// What the edges are collected for.
    #[must_use]
    #[inline]
    pub const fn mode(&self) -> TraceMode {
        self.mode
    }

    /// Reports `value` as a reference that CPython does not own, such as a suspended
    /// generator's frame slot that holds the generator itself.
    ///
    /// It keeps the referent alive exactly like [`Tracer::value`]. Only the cyclic-garbage
    /// census of an explicit `gc.collect()` does not follow it. CPython frees such an object
    /// by reference counting, so the census must not see a cycle through this edge.
    #[inline]
    pub fn borrowed(&mut self, value: Value) {
        if self.mode != TraceMode::Census {
            self.value(value);
        }
    }

    /// Reports a frame's initialized slots, ignoring borrowed references during the cycle census.
    #[inline]
    pub fn borrowed_slots(&mut self, slots: &[Value]) {
        if self.mode != TraceMode::Census {
            if slots.len() >= 2 * SKIP_BLOCK {
                self.items_skipping(slots);
            } else {
                self.values(slots);
            }
        }
    }

    /// Reports `value` if it is a heap value; immediates are ignored.
    #[inline]
    pub fn value(&mut self, value: Value) {
        if value.is_heap() {
            self.object(value.as_ptr::<GcHeader>());
        }
    }

    /// Reports an immutable shared owner. During a collector mark walk, repeated
    /// consecutive reports can share one pending or already processed reference. Other
    /// graph walks must see every edge, including census and verifier walks.
    #[inline]
    pub fn shared_owner(&mut self, value: Value) {
        if !self.dedup_shared_owners || !value.is_heap() {
            self.value(value);
            return;
        }
        let owner = NonNull::new(value.as_ptr::<GcHeader>()).expect("heap value is non-null");
        if self.shared_owner != Some(owner) {
            self.shared_owner = Some(owner);
            self.pending.push(owner);
        }
    }

    pub(crate) const fn begin_shared_owner_dedup(&mut self) {
        self.shared_owner = None;
        self.dedup_shared_owners = true;
    }

    pub(crate) const fn end_shared_owner_dedup(&mut self) {
        self.dedup_shared_owners = false;
        self.shared_owner = None;
    }

    /// Reports every heap value in `values`.
    #[inline]
    pub fn values(&mut self, values: &[Value]) {
        for &value in values {
            self.value(value);
        }
    }

    /// [`Self::values`] for a container's items (a list's): a long run of them that starts
    /// with an immediate may be all numbers, so it is scanned by [`Self::items_skipping`];
    /// anything else takes the plain loop, which costs one length test per call more.
    #[inline]
    pub fn items(&mut self, values: &[Value]) {
        match values {
            [first, ..] if values.len() >= 2 * SKIP_BLOCK && !first.is_heap() => {
                self.items_skipping(values);
            }
            _ => self.values(values),
        }
    }

    /// Reports every heap value in `values`. At an immediate followed by at least a block,
    /// [`immediate_blocks`] counts the whole blocks of [`SKIP_BLOCK`] values after it that
    /// hold no heap value (one branch-free test per block, [`any_heap`]), and they are
    /// skipped; when the next block mixes both kinds, its values take the plain loop before
    /// another test, so a mix pays at most one test per block.
    #[inline(never)]
    fn items_skipping(&mut self, values: &[Value]) {
        let mut index = 0;
        let mut test_from = 0;
        while let Some(&value) = values.get(index) {
            index += 1;
            if value.is_heap() {
                self.object(value.as_ptr::<GcHeader>());
            } else if index >= test_from && values.len() - index >= SKIP_BLOCK {
                let skipped = immediate_blocks(&values[index..]);
                index += skipped;
                if skipped == 0 {
                    test_from = index + SKIP_BLOCK;
                }
            }
        }
    }

    /// Reports a raw pointer to the start of a heap object; null is ignored.
    #[inline]
    pub fn object<T>(&mut self, object: *mut T) {
        if let Some(object) = NonNull::new(object.cast::<GcHeader>()) {
            self.pending.push(object);
        }
    }

    /// [`Self::buffer`] for an owner that reads only the first `bytes` bytes of `buffer` and
    /// never writes past them. A major collection gives the pages of a large buffer past
    /// the largest extent its live owners reported back to the system
    /// ([`Heap::trim_buffers`](crate::Heap)): an owner that may still write or read further
    /// (an append buffer's latest string) reports an extent covering the whole buffer
    /// (`usize::MAX`). Only extents are recorded, so every owner of a buffer reported this
    /// way must report it this way: a plain [`Self::buffer`] report does not keep pages.
    #[inline]
    pub fn buffer_extent<T>(&mut self, buffer: *const T, bytes: usize) {
        if buffer.is_null() {
            return;
        }
        let header = buffer.cast::<u8>().wrapping_sub(GcHeader::SIZE);
        if self.record_extents && self.mode == TraceMode::Mark {
            self.extents.push((header.addr(), bytes));
        }
        self.object(header.cast_mut());
    }

    /// Starts or stops recording [`Self::buffer_extent`] reports (a major cycle's marking).
    pub(crate) fn record_buffer_extents(&mut self, on: bool) {
        self.record_extents = on;
        if !on {
            self.extents.clear();
        }
    }

    /// The extents recorded in this cycle, which stops recording.
    pub(crate) fn take_buffer_extents(&mut self) -> Vec<(usize, usize)> {
        self.record_extents = false;
        core::mem::take(&mut self.extents)
    }

    /// Reports a buffer from [`Heap::alloc_buffer`](crate::Heap::alloc_buffer) or
    /// [`Heap::resize_buffer`](crate::Heap::resize_buffer), by the pointer those returned, so
    /// it stays alive; null is ignored. The `Value`s kept in it are reported separately.
    #[inline]
    pub fn buffer<T>(&mut self, buffer: *const T) {
        if !buffer.is_null() {
            let header = buffer.cast::<u8>().wrapping_sub(GcHeader::SIZE);
            self.object(header.cast_mut());
        }
    }

    /// Reports `owner`, the object being traced, as a weak-key table whose entries the
    /// collector settles with `ops` after marking (see [`EphemeronOps`]). Only marking
    /// records it: the census and the verifier, like every other walk, see none of the
    /// table's entries.
    #[inline]
    pub fn ephemerons(&mut self, owner: NonNull<GcHeader>, ops: &'static EphemeronOps) {
        if self.mode == TraceMode::Mark {
            self.ephemerons.push((owner, ops));
        }
    }

    /// Settles one entry of a weak-key table (from [`EphemeronOps::trace`]): reports `value`
    /// now if `liveness` reports `key` live, else keeps it until marking marks `key` (until
    /// the collection ends if it never does). An immediate value needs neither.
    #[inline]
    pub fn ephemeron(&mut self, liveness: &Liveness<'_>, key: Value, value: Value) {
        if !value.is_heap() {
            return;
        }
        if liveness.is_live(key) {
            self.value(value);
        } else {
            self.wait(key.addr(), value);
        }
    }

    fn wait(&mut self, key: usize, value: Value) {
        match self.waiting.entry(key) {
            Entry::Vacant(slot) => {
                slot.insert(Waiting::One(value));
            }
            Entry::Occupied(mut slot) => {
                let waiting = slot.get_mut();
                match waiting {
                    Waiting::One(first) => *waiting = Waiting::Many(Box::new(vec![*first, value])),
                    Waiting::Many(values) => values.push(value),
                }
            }
        }
    }

    /// Reports the values waiting for `object`, which marking has just marked.
    #[inline(always)]
    pub(crate) fn wake(&mut self, object: NonNull<GcHeader>) {
        if !self.waiting.is_empty() {
            self.wake_waiting(object);
        }
    }

    /// Whether no ephemeron entries are currently waiting on unmarked keys.
    #[inline(always)]
    pub(crate) fn has_no_waiting(&self) -> bool {
        self.waiting.is_empty()
    }

    /// Whether this tracer is recording buffer extents for a major cycle.
    #[inline(always)]
    pub(crate) const fn is_recording_extents(&self) -> bool {
        self.record_extents
    }

    /// Merges ephemeron tables and buffer extents collected by a parallel worker's local
    /// tracer into `self`.
    pub(crate) fn merge_from_worker(&mut self, mut worker: Self) {
        if !worker.ephemerons.is_empty() {
            self.ephemerons.append(&mut worker.ephemerons);
        }
        if !worker.extents.is_empty() {
            self.extents.append(&mut worker.extents);
        }
    }

    #[inline(never)]
    fn wake_waiting(&mut self, object: NonNull<GcHeader>) {
        match self.waiting.remove(&object.addr().get()) {
            None => {}
            Some(Waiting::One(value)) => self.value(value),
            Some(Waiting::Many(values)) => self.values(&values),
        }
    }

    /// Calls `visit` with each key a settled entry still waits for.
    #[cfg(debug_assertions)]
    pub(crate) fn for_each_waiting_key(&self, mut visit: impl FnMut(NonNull<GcHeader>)) {
        for &key in self.waiting.keys() {
            visit(NonNull::new(core::ptr::with_exposed_provenance_mut(key)).expect("a heap key"));
        }
    }

    /// The weak-key table reported `index`th in this collection, if any.
    #[cfg(test)]
    pub(crate) fn ephemeron_table(&self, index: usize) -> Option<(NonNull<GcHeader>, &'static EphemeronOps)> {
        self.ephemerons.get(index).copied()
    }

    /// The next weak-key table reported in this collection that is not settled yet, if any,
    /// counted as settled from now on.
    pub(crate) fn next_unsettled_table(&mut self) -> Option<(NonNull<GcHeader>, &'static EphemeronOps)> {
        let table = self.ephemerons.get(self.settled).copied()?;
        self.settled += 1;
        Some(table)
    }

    /// Takes every weak-key table reported in this collection, leaving none, and forgets
    /// the entries still waiting for their keys: those keys are dead.
    pub(crate) fn take_ephemeron_tables(&mut self) -> Vec<(NonNull<GcHeader>, &'static EphemeronOps)> {
        self.forget_waiting();
        core::mem::take(&mut self.ephemerons)
    }

    fn forget_waiting(&mut self) {
        self.settled = 0;
        self.waiting.clear();
        self.waiting.shrink_to(WAITING_KEPT);
    }

    /// Takes the most recently reported reference that has not been taken yet.
    pub fn pop(&mut self) -> Option<NonNull<GcHeader>> {
        self.pending.pop()
    }

    /// Mutable access to the raw pending edge buffer (for parallel oblet chunking).
    #[inline(always)]
    pub(crate) const fn pending_mut(&mut self) -> &mut Vec<NonNull<GcHeader>> {
        &mut self.pending
    }

    /// Whether every reported reference has been taken.
    pub(crate) const fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Drops every reported reference not taken yet, and every weak-key table reported.
    pub(crate) fn clear(&mut self) {
        self.pending.clear();
        self.ephemerons.clear();
        self.record_buffer_extents(false);
        self.forget_waiting();
    }

    /// Removes every pending reference to `object` before its address is reused.
    pub(crate) fn remove_pending(&mut self, object: NonNull<GcHeader>) {
        self.pending.retain(|&pending| pending != object);
    }

    /// The reported references not taken yet.
    pub(crate) fn pending(&self) -> &[NonNull<GcHeader>] {
        &self.pending
    }

    /// Pins an aging candidate reported through an ordinary root so this minor promotes it.
    pub(crate) fn pin(&mut self, object: NonNull<GcHeader>) {
        self.pins.push(object);
    }

    /// Takes the objects [`Self::pin`] noted, leaving the storage for the next minor.
    pub(crate) fn take_pins(&mut self) -> Vec<NonNull<GcHeader>> {
        core::mem::take(&mut self.pins)
    }

    /// Gives back the storage [`Self::take_pins`] took, emptied.
    pub(crate) fn return_pins(&mut self, mut pins: Vec<NonNull<GcHeader>>) {
        pins.clear();
        self.pins = pins;
    }

    /// Takes every reported reference not taken yet, in the order they were reported.
    pub(crate) fn drain(&mut self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        self.pending.drain(..)
    }
}

#[cfg(test)]
mod tests {
    use core::ptr::{self, NonNull};

    use abi::{GcHeader, Kind, Value};

    use super::Tracer;

    #[test]
    fn reports_heap_values_and_non_null_pointers_only() {
        let a = ptr::without_provenance_mut::<GcHeader>(0x1000);
        let b = ptr::without_provenance_mut::<GcHeader>(0x2000);
        let c = ptr::without_provenance_mut::<GcHeader>(0x3000);
        let mut tracer = Tracer::new();
        tracer.values(&[
            Value::NONE,
            Value::from_f64(1.5),
            Value::int(7).expect("small int"),
            Value::heap(Kind::List, a),
            Value::UNBOUND,
        ]);
        tracer.value(Value::heap(Kind::Obj, b));
        tracer.object(ptr::null_mut::<GcHeader>());
        tracer.object(c);
        let mut reported = Vec::new();
        while let Some(object) = tracer.pop() {
            reported.push(object.as_ptr().addr());
        }
        assert_eq!(reported, [0x3000, 0x2000, 0x1000]);
        assert!(tracer.pop().is_none());
    }

    /// A heap value anywhere in a long run of immediates (inside a tested block, at a block's
    /// last slot, in the tail shorter than a block) and in table entries past their first
    /// word is still reported, in order; hash words are never read as references.
    #[test]
    fn heap_values_among_immediates_are_reported_in_every_position() {
        let len = 3 * super::SKIP_BLOCK + 5;
        for at in [0, 7, super::SKIP_BLOCK - 1, super::SKIP_BLOCK, 2 * super::SKIP_BLOCK + 9, len - 1] {
            let object = ptr::without_provenance_mut::<GcHeader>(0x1000 + 16 * at);
            let mut values: Vec<Value> = (0..len)
                .map(|n| Value::int(n as i64).expect("small int"))
                .collect();
            values[at] = Value::heap(Kind::Str, object);
            let mut tracer = Tracer::new();
            tracer.items(&values);
            let reported: Vec<usize> = tracer.drain().map(|o| o.as_ptr().addr()).collect();
            assert_eq!(reported, [object.addr()], "heap value at {at}");
        }
        let heap = Value::heap(Kind::Str, ptr::without_provenance_mut::<GcHeader>(0x1000));
        let entry = |key: Value| [Value::from_bits(u64::MAX), key, Value::NONE];
        let mut entries = vec![entry(Value::NONE); 2 * super::SKIP_BLOCK];
        assert!(!super::any_heap_in::<3, 1>(&entries), "hash words are not references");
        entries[super::SKIP_BLOCK + 3][2] = heap;
        assert!(!super::any_heap_in::<3, 1>(&entries[..super::SKIP_BLOCK]));
        assert!(super::any_heap_in::<3, 1>(&entries[super::SKIP_BLOCK..]));
        assert!(!super::any_heap(&[Value::NONE; 4]) && super::any_heap(&[Value::NONE, heap]));
    }

    #[test]
    fn shared_owner_dedup_is_limited_to_one_mark_walk() {
        let owner = ptr::without_provenance_mut::<GcHeader>(0x1000);
        let value = Value::heap(Kind::Obj, owner);
        for mut tracer in [Tracer::new(), Tracer::for_census(), Tracer::for_verifier()] {
            tracer.shared_owner(value);
            tracer.shared_owner(value);
            assert_eq!(tracer.pending().len(), 2);
        }

        let mut tracer = Tracer::new();
        tracer.begin_shared_owner_dedup();
        tracer.shared_owner(value);
        tracer.shared_owner(value);
        assert_eq!(tracer.pending().len(), 1);
        assert!(tracer.pop().is_some());
        // Once popped, the collector has processed the owner in this same walk.
        tracer.shared_owner(value);
        assert!(tracer.pop().is_none());
        tracer.end_shared_owner_dedup();
        // The next slice or non-mark walk must report the edge again.
        tracer.shared_owner(value);
        assert!(tracer.pop().is_some());
        tracer.begin_shared_owner_dedup();
        tracer.shared_owner(value);
        assert!(tracer.pop().is_some());
        tracer.end_shared_owner_dedup();
    }

    #[test]
    fn removes_all_pending_copies_of_a_retired_object() {
        let [a, b, c] = [0x1000, 0x2000, 0x3000].map(|addr| {
            NonNull::new(ptr::without_provenance_mut::<GcHeader>(addr)).expect("non-null address")
        });
        let mut tracer = Tracer::new();
        for object in [a, b, a, c, a] {
            tracer.object(object.as_ptr());
        }
        tracer.remove_pending(a);
        assert_eq!(tracer.pending(), [b, c]);
    }
}
