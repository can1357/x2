//! [`Tracer`]: the sink a kind's trace function reports outgoing references to.

use core::ops::Range;
use core::ptr::NonNull;

use abi::{GcHeader, Value};

/// What a [`Tracer`] is collecting edges for.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TraceMode {
    /// Marking, and every other walk of the object graph (referents, finalization order).
    #[default]
    Mark,
    /// The cyclic-garbage census of an explicit `gc.collect()`, which ignores
    /// [`Tracer::borrowed`] references.
    Census,
    /// The verifier's walk ([`Heap::verify`](crate::Heap::verify)): a trace function may leave
    /// out edges the collector reaches by a final rescan instead of a write barrier.
    Verify,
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

    /// Bytes reserved for references not yet processed (the mark stack's capacity).
    pub(crate) const fn reserved_bytes(&self) -> usize {
        self.pending.capacity() * size_of::<NonNull<GcHeader>>()
    }

    const fn with_mode(mode: TraceMode) -> Self {
        Self {
            pending: Vec::new(),
            mode,
            items: 0..usize::MAX,
        }
    }

    /// An empty tracer for the cyclic-garbage census (`heap/cycles.rs`).
    pub(crate) const fn for_census() -> Self {
        Self::with_mode(TraceMode::Census)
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

    /// Reports `value` if it is a heap value; immediates are ignored.
    #[inline]
    pub fn value(&mut self, value: Value) {
        if value.is_heap() {
            self.object(value.as_ptr::<GcHeader>());
        }
    }

    /// Reports every heap value in `values`.
    #[inline]
    pub fn values(&mut self, values: &[Value]) {
        for &value in values {
            self.value(value);
        }
    }

    /// Reports a raw pointer to the start of a heap object; null is ignored.
    #[inline]
    pub fn object<T>(&mut self, object: *mut T) {
        if let Some(object) = NonNull::new(object.cast::<GcHeader>()) {
            self.pending.push(object);
        }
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

    /// Takes the most recently reported reference that has not been taken yet.
    pub fn pop(&mut self) -> Option<NonNull<GcHeader>> {
        self.pending.pop()
    }

    /// Whether every reported reference has been taken.
    pub(crate) const fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Drops every reported reference not taken yet.
    pub(crate) fn clear(&mut self) {
        self.pending.clear();
    }

    /// Removes every pending reference to `object` before its address is reused.
    pub(crate) fn remove_pending(&mut self, object: NonNull<GcHeader>) {
        self.pending.retain(|&pending| pending != object);
    }

    /// The reported references not taken yet.
    pub(crate) fn pending(&self) -> &[NonNull<GcHeader>] {
        &self.pending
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
