use super::{DUMMY, EMPTY, Probe, TableView};
use crate::Rt;

/// One bucket of an index table of a given width; its top two values are the EMPTY and DUMMY sentinels.
pub(super) trait Unit: Copy + Eq + Ord {
    /// The EMPTY bucket.
    const EMPTY: Self;
    /// The DUMMY (tombstone) bucket.
    const DUMMY: Self;
    /// An entry index known to be below the DUMMY sentinel.
    fn of(index: usize) -> Self;
    /// Widens a live entry index (below `DUMMY`) to `usize`.
    fn to_usize(self) -> usize;
}

macro_rules! units {
    ($($unit:ty),*) => {$(
        impl Unit for $unit {
            const EMPTY: Self = <$unit>::MAX;
            const DUMMY: Self = <$unit>::MAX - 1;

            /// Truncating is exact: a table of this width holds fewer entries than its
            /// sentinels.
            #[inline(always)]
            fn of(index: usize) -> Self {
                index as Self
            }

            #[inline(always)]
            fn to_usize(self) -> usize {
                self as usize
            }
        }
    )*};
}

units!(u8, u16, u32, u64);

/// Size of the probe-dependency bytes followed by the bucket array.
pub(super) const fn storage_bytes(slots: usize, width: usize) -> usize {
    slots * (width + 1)
}

/// Sets a bucket's sticky probe-dependency flag to the low byte of DUMMY.
///
/// # Safety
/// `flags` covers `slot`.
#[inline]
pub(super) const unsafe fn mark_probed(flags: *mut u8, slot: usize) {
    // SAFETY: `slot` belongs to the table covered by the flags.
    unsafe { flags.add(slot).write(DUMMY as u8) };
}

/// Reads the low byte of the sentinel to write on deletion.
///
/// # Safety
/// `flags` covers `slot` and has been initialized to EMPTY, except where marked DUMMY.
#[inline]
pub(super) const unsafe fn removal_byte(flags: *const u8, slot: usize) -> u8 {
    // SAFETY: `slot` belongs to the table covered by the flags.
    unsafe { flags.add(slot).read() }
}

/// Indexes the live range of `table` into the fresh, all-EMPTY index `indices` of
/// `slots` buckets of `U`, by their stored (or cached string) hashes: [`super::rebuild`]'s
/// last step, monomorphised per width so the probe loop has no width dispatch.
///
/// # Safety
/// `indices` holds `slots` buckets of `U`, all EMPTY, preceded by `slots` bytes of flag
/// storage; `live.end < slots`; `table` views the new entry storage, whose entries are live.
pub(super) unsafe fn fill<U: Unit>(
    rt: &Rt,
    table: TableView,
    indices: *mut u8,
    slots: usize,
    live: core::ops::Range<usize>,
) -> bool {
    let buckets = indices.cast::<U>();
    let flags = indices.wrapping_sub(slots);
    let mut collisions = false;
    for entry in live {
        let hash = table.stored_hash(rt, entry, table.key(entry));
        let mut probe = Probe::new(hash, slots);
        // SAFETY: probe slots are below `slots`; all buckets are initialized.
        unsafe {
            if buckets.add(probe.slot).read_unaligned() != U::EMPTY {
                if !collisions {
                    flags.write_bytes(EMPTY as u8, slots);
                    collisions = true;
                }
                loop {
                    mark_probed(flags, probe.slot);
                    probe.advance();
                    if buckets.add(probe.slot).read_unaligned() == U::EMPTY {
                        break;
                    }
                }
            }
            buckets.add(probe.slot).write_unaligned(U::of(entry));
        }
    }
    collisions
}

/// Selects the smallest bucket-index width for a power-of-two slot count.
#[inline]
pub(super) const fn width(slots: usize) -> usize {
    if slots <= 256 {
        1
    } else if slots <= 65_536 {
        2
    } else if slots as u64 <= 1_u64 << 32 {
        4
    } else {
        8
    }
}

#[cfg(test)]
const fn maximum(width: usize) -> u64 {
    match width {
        1 => u8::MAX as u64,
        2 => u16::MAX as u64,
        4 => u32::MAX as u64,
        _ => u64::MAX,
    }
}

/// Reads one bucket of known unit width `U` without width dispatch or sentinel biasing.
///
/// # Safety
/// `indices` covers `slot` at width `size_of::<U>()`.
#[inline(always)]
pub(super) unsafe fn load_unit<U: Unit>(indices: *const u8, slot: usize) -> U {
    // SAFETY: forwarded buffer bounds; compact buckets need not be aligned.
    unsafe { indices.cast::<U>().add(slot).read_unaligned() }
}

/// Encodes one bucket index using `slots` directly, avoiding a `slot * width` multiply.
///
/// # Safety
/// `indices` exclusively owns `slot` within a `slots`-bucket table.
#[inline(always)]
pub(super) unsafe fn store_for_slots(indices: *mut u8, slots: usize, slot: usize, index: usize) {
    // SAFETY: forwarded buffer bounds; `slots` determines the exact bucket width.
    unsafe {
        if slots <= 256 {
            indices.add(slot).write(index as u8);
        } else if slots <= 65_536 {
            indices.cast::<u16>().add(slot).write_unaligned(index as u16);
        } else if slots as u64 <= 1_u64 << 32 {
            indices.cast::<u32>().add(slot).write_unaligned(index as u32);
        } else {
            indices.cast::<u64>().add(slot).write_unaligned(index as u64);
        }
    }
}

/// Decodes one bucket index, including its empty and tombstone sentinels.
///
/// # Safety
/// `indices` covers `slot` at the supplied `width`.
#[inline(always)]
pub(super) unsafe fn load(indices: *const u8, slot: usize, width: usize) -> usize {
    // Bias before widening: the two sentinels wrap to 0/1 in the narrow unit, then
    // subtracting the bias at full width gives EMPTY/DUMMY without another width test.
    // SAFETY: forwarded buffer bounds; the compact buckets need not be aligned.
    let biased = unsafe {
        let p = indices.add(slot * width);
        match width {
            1 => usize::from(p.read().wrapping_add(2)),
            2 => usize::from(p.cast::<u16>().read_unaligned().wrapping_add(2)),
            4 => p.cast::<u32>().read_unaligned().wrapping_add(2) as usize,
            _ => return p.cast::<u64>().read_unaligned() as usize,
        }
    };
    biased.wrapping_sub(2)
}

/// Encodes one bucket index without disturbing adjacent compact slots.
///
/// # Safety
/// `indices` exclusively owns `slot` at the supplied `width`.
pub(super) const unsafe fn store(indices: *mut u8, slot: usize, width: usize, index: usize) {
    // Truncation encodes the two reserved top values at every width.
    // SAFETY: forwarded buffer bounds; writes touch exactly the requested slot.
    unsafe {
        let p = indices.add(slot * width);
        match width {
            1 => p.write(index as u8),
            2 => p.cast::<u16>().write_unaligned(index as u16),
            4 => p.cast::<u32>().write_unaligned(index as u32),
            _ => p.cast::<u64>().write_unaligned(index as u64),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DUMMY, EMPTY, load, mark_probed, maximum, removal_byte, storage_bytes, store, width,
    };

    #[test]
    fn probe_flags_cover_the_table_without_touching_adjacent_buckets() {
        for slots in [8, 256, 512] {
            let width = width(slots);
            let mut bytes = vec![EMPTY as u8; storage_bytes(slots, width)];
            let flags = bytes.as_mut_ptr();
            // SAFETY: the initialized flags cover exactly `slots` buckets.
            unsafe {
                mark_probed(flags, 0);
                mark_probed(flags, slots - 1);
                for slot in 0..slots {
                    let expected = if slot == 0 || slot == slots - 1 {
                        DUMMY
                    } else {
                        EMPTY
                    };
                    assert_eq!(removal_byte(flags, slot), expected as u8);
                }
            }
            assert!(bytes[slots..].iter().all(|&byte| byte == EMPTY as u8));
        }
    }

    #[test]
    fn compact_index_width_boundaries_and_reserved_values() {
        assert_eq!(width(256), 1);
        assert_eq!(width(512), 2);
        assert_eq!(width(65_536), 2);
        assert_eq!(width(131_072), 4);
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(width(1 << 32), 4);
            assert_eq!(width(1 << 33), 8);
        }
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
