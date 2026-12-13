//! Small-object size classes: 16-byte steps up to 256 bytes, then four classes per doubling
//! up to [`MAX_SMALL_SIZE`]. Larger objects are large objects (`large.rs`).
//!
//! Every class size is a multiple of 16, so slots in an arena aligned to 16 are 16-byte
//! aligned. Sizes are whole-object sizes, header included.

/// Byte size of each class, ascending.
const CLASS_SIZES: [u16; CLASS_COUNT] = [
    16, 32, 48, 64, 80, 96, 112, 128, 144, 160, 176, 192, 208, 224, 240, 256, //
    320, 384, 448, 512, 640, 768, 896, 1024, 1280, 1536, 1792, 2048, //
    2560, 3072, 3584, 4096, 5120, 6144, 7168, 8192,
];

/// Number of small-object size classes.
pub const CLASS_COUNT: usize = 36;

/// Number of size classes served by 8 KiB Green Tea spans (`16..=512` bytes, indices `0..20`).
pub const GT_CLASS_COUNT: usize = 20;

/// Fixed-point shift for Green Tea span reciprocal slot division (`offset < 8192`).
pub const GT_MAGIC_SHIFT: u32 = 40;

/// Precomputed reciprocal multipliers `ceil(2**40 / class_size)` for every Green Tea class.
pub const GT_SLOT_MAGIC: [u64; GT_CLASS_COUNT] = gt_slot_magic();

const fn gt_slot_magic() -> [u64; GT_CLASS_COUNT] {
    let mut table = [0; GT_CLASS_COUNT];
    let mut i = 0;
    while i < GT_CLASS_COUNT {
        table[i] = (1_u64 << GT_MAGIC_SHIFT).div_ceil(CLASS_SIZES[i] as u64);
        i += 1;
    }
    table
}

/// Largest object size served by the size classes; anything bigger is a large object.
pub const MAX_SMALL_SIZE: usize = CLASS_SIZES[CLASS_COUNT - 1] as usize;

/// The header `layout` value of a large object, which has no size class.
pub const LARGE_LAYOUT: u16 = u16::MAX;

/// Sizes are looked up in 16-byte granules.
const GRANULE: usize = 16;

/// One table entry per granule count `ceil(size / 16)` from 0 to `MAX_SMALL_SIZE / 16`.
const GRANULE_COUNT: usize = MAX_SMALL_SIZE / GRANULE + 1;

/// Smallest class whose size holds `granule * 16` bytes, for every granule count.
const CLASS_OF_GRANULE: [u8; GRANULE_COUNT] = class_of_granule();

const fn class_of_granule() -> [u8; GRANULE_COUNT] {
    let mut table = [0; GRANULE_COUNT];
    let mut granule = 0;
    let mut class = 0;
    while granule < GRANULE_COUNT {
        // Adjacent classes differ by at least one granule, so one step always suffices.
        if granule * GRANULE > CLASS_SIZES[class] as usize {
            class += 1;
        }
        table[granule] = class as u8;
        granule += 1;
    }
    table
}

/// A small-object size class: the index into the class table.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SizeClass(u8);

impl SizeClass {
    /// The smallest class holding an object of `size` bytes, or `None` for a large object.
    /// Sizes below the 16-byte header still occupy one 16-byte slot.
    #[inline(always)]
    pub const fn for_size(size: usize) -> Option<Self> {
        if size > MAX_SMALL_SIZE {
            return None;
        }
        Some(Self(CLASS_OF_GRANULE[size.div_ceil(GRANULE)]))
    }

    /// The class at position `index` of the class table, which must be below `CLASS_COUNT`.
    #[inline(always)]
    pub const fn from_index(index: usize) -> Self {
        debug_assert!(index < CLASS_COUNT, "size class index out of range");
        Self(index as u8)
    }

    /// Position of this class in the class table.
    #[inline(always)]
    pub const fn index(self) -> usize {
        self.0 as usize
    }

    /// Slot size in bytes.
    #[inline(always)]
    pub const fn bytes(self) -> usize {
        CLASS_SIZES[self.0 as usize] as usize
    }

    /// The value stored in the header's `layout` field for objects of this class.
    #[inline(always)]
    pub const fn layout(self) -> u16 {
        self.0 as u16
    }

    /// Whether objects of this class live in 8 KiB Green Tea spans (`<= 512` bytes).
    #[inline(always)]
    pub const fn is_green_tea(self) -> bool {
        (self.0 as usize) < GT_CLASS_COUNT
    }
}

#[cfg(test)]
mod tests {
    use super::{CLASS_COUNT, CLASS_SIZES, MAX_SMALL_SIZE, SizeClass};

    #[test]
    fn class_sizes_are_ascending_multiples_of_16() {
        assert_eq!(CLASS_SIZES[0], 16);
        assert_eq!(MAX_SMALL_SIZE, 8192);
        for pair in CLASS_SIZES.windows(2) {
            assert!(pair[0] < pair[1], "{pair:?}");
        }
        for size in CLASS_SIZES {
            assert!(size.is_multiple_of(16), "{size}");
        }
    }

    #[test]
    fn tiny_sizes_use_the_16_byte_class() {
        for size in [0, 1, 15, 16] {
            let class = SizeClass::for_size(size).expect("small");
            assert_eq!(class.index(), 0);
            assert_eq!(class.bytes(), 16);
        }
    }

    #[test]
    fn exact_class_sizes_and_one_over() {
        for (index, &size) in CLASS_SIZES.iter().enumerate() {
            let size = size as usize;
            let exact = SizeClass::for_size(size).expect("small");
            assert_eq!(exact.index(), index);
            assert_eq!(exact.bytes(), size);
            assert_eq!(exact.layout(), index as u16);
            let over = SizeClass::for_size(size + 1);
            if index + 1 < CLASS_COUNT {
                assert_eq!(over.expect("small").index(), index + 1, "size {}", size + 1);
            } else {
                assert_eq!(over, None, "size {}", size + 1);
            }
        }
    }

    #[test]
    fn every_size_gets_the_smallest_fitting_class() {
        for size in 0..=MAX_SMALL_SIZE {
            let class = SizeClass::for_size(size).expect("small");
            assert!(class.bytes() >= size.max(16), "size {size}");
            if class.index() > 0 {
                assert!(
                    (CLASS_SIZES[class.index() - 1] as usize) < size,
                    "size {size}"
                );
            }
        }
    }

    #[test]
    fn large_object_threshold() {
        assert_eq!(
            SizeClass::for_size(MAX_SMALL_SIZE).map(SizeClass::bytes),
            Some(MAX_SMALL_SIZE)
        );
        assert_eq!(SizeClass::for_size(MAX_SMALL_SIZE + 1), None);
        assert_eq!(SizeClass::for_size(usize::MAX), None);
    }
}
