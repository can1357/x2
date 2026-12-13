//! The large-object side of heap images (ADR 0213).

use core::ptr::NonNull;

use abi::GcHeader;

use super::{LargeObjects, mapped_size};
use crate::error::HeapError;

/// What a heap image records of one large object besides its bytes.
pub(crate) struct LargeEntry {
    /// The object.
    pub(crate) object: NonNull<GcHeader>,
    /// Its slot size.
    pub(crate) size: usize,
    /// Whole pages counted for it.
    pub(crate) used: usize,
    /// Whether its kind holds no references.
    pub(crate) leaf: bool,
    /// Whether it survived a collection.
    pub(crate) old: bool,
    /// Whether `gc.freeze()` froze it.
    pub(crate) frozen: bool,
}

impl LargeObjects {
    /// Every large object, in address order, for a capture.
    pub(crate) fn image_entries(&self) -> Vec<LargeEntry> {
        self.objects
            .values()
            .map(|object| LargeEntry {
                object: object.header(),
                size: object.slot_size,
                used: object.used,
                leaf: object.leaf,
                old: object.old,
                frozen: object.frozen,
            })
            .collect()
    }

    /// Allocates a large object of slot size `size` for a restored image, already old, and
    /// returns its first byte and the pages counted for it. The caller copies its bytes.
    pub(crate) fn restore_object(&mut self, size: usize, leaf: bool) -> Result<(NonNull<u8>, usize), HeapError> {
        let mapped = mapped_size(size)?;
        let (base, _) = self.alloc(size, mapped, mapped, leaf)?;
        let object = self
            .objects
            .get_mut(&base.addr().get())
            .expect("a large object allocated just now");
        object.old = true;
        let used = object.used;
        if leaf {
            // Restored objects are old, not fresh: no minor ages them.
            self.fresh_leaves -= 1;
            self.old_leaf += used;
        }
        Ok((base, used))
    }
}
