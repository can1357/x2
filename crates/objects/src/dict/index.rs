use super::{DUMMY, EMPTY, Probe, TableView};
use crate::Rt;

/// One bucket of an index table of a given width; its maximum value is the EMPTY sentinel.
pub(super) trait Unit: Copy + Eq {
    /// The EMPTY bucket.
    const EMPTY: Self;
    /// An entry index known to be below the DUMMY sentinel.
    fn of(index: usize) -> Self;
}

macro_rules! units {
    ($($unit:ty),*) => {$(
        impl Unit for $unit {
            const EMPTY: Self = <$unit>::MAX;

            /// Truncating is exact: a table of this width holds fewer entries than its
            /// sentinels.
            #[inline(always)]
            fn of(index: usize) -> Self {
                index as Self
            }
        }
    )*};
}

units!(u8, u16, u32, u64);

/// Indexes the first `live` entries of `table` into the fresh, all-EMPTY index `indices` of
/// `slots` buckets of `U`, by their stored (or cached string) hashes: [`super::rebuild`]'s
/// last step, monomorphised per width so the probe loop has no width dispatch.
///
/// # Safety
/// `indices` holds `slots` buckets of `U`, all EMPTY; `live < slots`; `table` views the
/// dict's new entry storage, whose first `live` entries are live.
pub(super) unsafe fn fill<U: Unit>(
    rt: &Rt,
    table: TableView,
    indices: *mut u8,
    slots: usize,
    live: usize,
) {
    let buckets = indices.cast::<U>();
    for entry in 0..live {
        let hash = table.stored_hash(rt, entry, table.key(entry));
        let mut probe = Probe::new(hash, slots);
        // SAFETY: probe slots are below `slots`; buckets are read and written unaligned
        // because the index table follows the entries with alignment 1.
        unsafe {
            while buckets.add(probe.slot).read_unaligned() != U::EMPTY {
                probe.advance();
            }
            buckets.add(probe.slot).write_unaligned(U::of(entry));
        }
    }
}

/// Selects the smallest bucket-index width for a power-of-two slot count.
pub(super) const fn width(slots: usize) -> usize {
    if slots <= 256 {
        1
    } else if slots <= 65_536 {
        2
    } else if slots <= 4_294_967_296 {
        4
    } else {
        8
    }
}

const fn maximum(width: usize) -> u64 {
    match width {
        1 => u8::MAX as u64,
        2 => u16::MAX as u64,
        4 => u32::MAX as u64,
        _ => u64::MAX,
    }
}

/// Decodes one bucket index, including its empty and tombstone sentinels.
///
/// # Safety
/// `indices` covers `slot` at the supplied `width`.
pub(super) unsafe fn load(indices: *const u8, slot: usize, width: usize) -> usize {
    // SAFETY: forwarded buffer bounds; unaligned reads also permit compact 2/4/8-byte slots.
    let raw = unsafe {
        let p = indices.add(slot * width);
        match width {
            1 => u64::from(p.read()),
            2 => u64::from(p.cast::<u16>().read_unaligned()),
            4 => u64::from(p.cast::<u32>().read_unaligned()),
            _ => p.cast::<u64>().read_unaligned(),
        }
    };
    let maximum = maximum(width);
    if raw == maximum {
        EMPTY
    } else if raw == maximum - 1 {
        DUMMY
    } else {
        raw as usize
    }
}

/// Encodes one bucket index without disturbing adjacent compact slots.
///
/// # Safety
/// `indices` exclusively owns `slot` at the supplied `width`.
pub(super) const unsafe fn store(indices: *mut u8, slot: usize, width: usize, index: usize) {
    let raw = match index {
        EMPTY => maximum(width),
        DUMMY => maximum(width) - 1,
        _ => index as u64,
    };
    // SAFETY: forwarded buffer bounds; writes touch exactly the requested slot.
    unsafe {
        let p = indices.add(slot * width);
        match width {
            1 => p.write(raw as u8),
            2 => p.cast::<u16>().write_unaligned(raw as u16),
            4 => p.cast::<u32>().write_unaligned(raw as u32),
            _ => p.cast::<u64>().write_unaligned(raw),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DUMMY, EMPTY, load, maximum, store, width};

    #[test]
    fn compact_index_width_boundaries_and_reserved_values() {
        assert_eq!(width(256), 1);
        assert_eq!(width(512), 2);
        assert_eq!(width(65_536), 2);
        assert_eq!(width(131_072), 4);
        assert_eq!(width(4_294_967_296), 4);
        assert_eq!(width(8_589_934_592), 8);
        for bytes in [1, 2, 4, 8] {
            let mut buffer = [0xa5_u8; 40];
            let values = [EMPTY, 0, (maximum(bytes) - 2) as usize, DUMMY];
            for (slot, index) in values.into_iter().enumerate() {
                // SAFETY: four slots of at most eight bytes fit in the local buffer.
                unsafe { store(buffer.as_mut_ptr(), slot, bytes, index) };
            }
            for (slot, expected) in values.into_iter().enumerate() {
                // SAFETY: every slot was initialized above and the buffer has not moved.
                assert_eq!(unsafe { load(buffer.as_ptr(), slot, bytes) }, expected);
            }
            assert!(buffer[4 * bytes..].iter().all(|byte| *byte == 0xa5));
        }
    }
}
