//! The storage of a `SharedArrayBuffer` (ADR 0190): one zeroed allocation, owned by an `Arc`
//! so that every interpreter of the process can hold it. Each `SharedArrayBuffer` object, in
//! whichever interpreter, wraps its own [`super::BackingCell`] over the store's bytes; the
//! cell keeps the store alive, and so do messages carrying it between workers.
//!
//! The capacity is reserved at construction (`maxByteLength` for a growable buffer), so the
//! bytes never move. The byte length grows monotonically; a cell copies it lazily
//! ([`super::BackingCell::sync_shared`]), so a view can see another agent's growth only after
//! its next length read, never a shrink.
//!
//! Plain element reads and writes through views are unordered accesses (ECMAScript's
//! `Unordered`); `Atomics` operates on the same bytes with sequentially consistent hardware
//! atomics, and its waiter list (`atomics.rs`) is keyed by the element's address, which is
//! the same in every interpreter.

use core::alloc::Layout;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// Alignment of a store: covers every element width, so aligned typed-array elements are
/// aligned for the hardware atomics.
const ALIGN: usize = 16;

/// Shared bytes of a `SharedArrayBuffer`.
pub(crate) struct SharedStore {
    data: *mut u8,
    capacity: usize,
    len: AtomicUsize,
    /// `maxByteLength` of a growable buffer (`None`: fixed length).
    max: Option<usize>,
    /// Serializes `grow`, which must compare and raise the length as one step.
    growing: Mutex<()>,
}

// SAFETY: the store owns its allocation, which never moves or shrinks while the store
// lives; the length is atomic and growth is serialized; element bytes are accessed through
// raw pointers under ECMAScript's shared memory model.
unsafe impl Send for SharedStore {}
// SAFETY: as above.
unsafe impl Sync for SharedStore {}

impl SharedStore {
    /// A zeroed store of `len` visible bytes (growable up to `max` when given); `None` when
    /// the allocator refuses.
    pub(crate) fn new(len: usize, max: Option<usize>) -> Option<Self> {
        let capacity = max.unwrap_or(len);
        debug_assert!(len <= capacity);
        let layout = Layout::from_size_align(capacity.max(1), ALIGN).ok()?;
        // SAFETY: the layout has a nonzero size.
        let data = unsafe { std::alloc::alloc_zeroed(layout) };
        (!data.is_null()).then(|| Self {
            data,
            capacity,
            len: AtomicUsize::new(len),
            max,
            growing: Mutex::new(()),
        })
    }

    /// The first byte.
    pub(crate) fn data(&self) -> *mut u8 {
        self.data
    }

    /// The reserved bytes.
    pub(crate) fn capacity(&self) -> usize {
        self.capacity
    }

    /// The current byte length.
    pub(crate) fn len(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }

    /// `maxByteLength` of a growable store.
    pub(crate) fn max(&self) -> Option<usize> {
        self.max
    }

    /// `grow(length)`: raises the length to `length`; false when it would shrink or exceed
    /// the capacity (nothing changes then). The new bytes are zero: nothing writes beyond the
    /// length.
    pub(crate) fn grow(&self, length: usize) -> bool {
        let _guard = self.growing.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let old = self.len.load(Ordering::Acquire);
        if length < old || length > self.capacity || self.max.is_none() {
            return false;
        }
        self.len.store(length, Ordering::Release);
        true
    }
}

impl Drop for SharedStore {
    fn drop(&mut self) {
        let layout = Layout::from_size_align(self.capacity.max(1), ALIGN).expect("layout made at construction");
        // SAFETY: allocated in `new` with this layout and freed once.
        unsafe { std::alloc::dealloc(self.data, layout) };
    }
}
