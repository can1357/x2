//! Vector skip for fixed-width search prefixes. One step rules out sixteen match
//! starts, so the exact scalar probe only reads blocks that can hold a prefix.

use core::ops::Range;

/// Match starts examined by one vector step.
const BLOCK: usize = 16;
/// Most prefix offsets one step tests.
const TESTS: usize = 4;
/// Mask bits [`Sieve::candidates`] reports per match start.
const BITS: u32 = if cfg!(target_arch = "aarch64") { 4 } else { 1 };

/// Whether the byte at one prefix offset can belong to each of eight buckets of arms:
/// both of its nibbles must occur in a byte that an arm of the bucket accepts there.
#[derive(Clone, Copy)]
struct Test {
    offset: usize,
    /// Buckets accepting each low nibble.
    low: [u8; BLOCK],
    /// Buckets accepting each high nibble.
    high: [u8; BLOCK],
}

/// A necessary condition for a prefix to start at a byte: one bucket passes every test.
pub(super) struct Sieve {
    tests: [Test; TESTS],
    count: usize,
}

impl Sieve {
    /// Builds the sieve of `arms` alternatives of `width` units each. `lanes` gives,
    /// for a byte, bit `arm * width + offset` of every unit accepting it. Returns
    /// `None` when no choice of offsets is expected to clear whole blocks.
    pub(super) fn new(arms: usize, width: usize, lanes: impl Fn(u8) -> u64) -> Option<Self> {
        // The sixteen-entry byte-table lookup of this CPU, if it has one: SSSE3 or NEON.
        #[cfg(target_arch = "x86_64")]
        let lookup = std::arch::is_x86_feature_detected!("ssse3");
        #[cfg(target_arch = "aarch64")]
        let lookup = std::arch::is_aarch64_feature_detected!("neon");
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let lookup = false;
        if !lookup {
            return None;
        }
        // Nibbles of the bytes each unit accepts, indexed by its lane bit.
        let mut low = [0u16; u64::BITS as usize];
        let mut high = [0u16; u64::BITS as usize];
        for byte in 0..=u8::MAX {
            let mut bits = lanes(byte);
            while bits != 0 {
                let unit = bits.trailing_zeros() as usize;
                low[unit] |= 1 << (byte & 15);
                high[unit] |= 1 << (byte >> 4);
                bits &= bits - 1;
            }
        }
        // Bytes passing a unit's two nibble tables: a superset of its members.
        let passing = |unit: usize| u64::from(low[unit].count_ones() * high[unit].count_ones());
        let mut sieve = Self {
            tests: [Test {
                offset: 0,
                low: [0; BLOCK],
                high: [0; BLOCK],
            }; TESTS],
            count: 0,
        };
        // Per arm, the byte tuples passing the tests chosen so far. The subject is
        // unknown: weigh all bytes equally, and add each time the most selective offset.
        let mut tuples = [1u64; u64::BITS as usize];
        while sieve.count < TESTS.min(width) {
            let chosen = &sieve.tests[..sieve.count];
            let cost = |offset: &usize| -> u64 {
                (0..arms)
                    .map(|arm| tuples[arm] * passing(arm * width + offset))
                    .sum()
            };
            let offset = (0..width)
                .filter(|&offset| chosen.iter().all(|test| test.offset != offset))
                .min_by_key(cost)
                .expect("an untested offset");
            if cost(&offset) == tuples[..arms].iter().sum::<u64>() * 256 {
                break; // The remaining offsets accept every byte in every arm.
            }
            let test = &mut sieve.tests[sieve.count];
            test.offset = offset;
            for (arm, tuple) in tuples.iter_mut().enumerate().take(arms) {
                let unit = arm * width + offset;
                let bucket = 1 << (arm % 8);
                for nibble in 0..BLOCK {
                    if (low[unit] >> nibble) & 1 != 0 {
                        test.low[nibble] |= bucket;
                    }
                    if (high[unit] >> nibble) & 1 != 0 {
                        test.high[nibble] |= bucket;
                    }
                }
                *tuple *= passing(unit);
            }
            sieve.count += 1;
        }
        // Worth a vector step only if it is expected to leave at most one start a block.
        let candidates = tuples[..arms].iter().sum::<u64>() * BLOCK as u64;
        (candidates <= 256u64.pow(sieve.count as u32)).then_some(sieve)
    }

    /// Skips the blocks of match starts from `*at` on that cannot begin a `width`-unit
    /// prefix, and leaves `*at` after the block it stops in. Returns the bytes of the
    /// prefixes which that block may begin, or `None` once less than a block of starts
    /// with their whole prefixes remains in `window`.
    pub(super) fn next(&self, window: &[u8], at: &mut usize, width: usize) -> Option<Range<usize>> {
        // SAFETY: `new` builds a sieve only on a CPU with the feature `advance` enables.
        unsafe { self.advance(window, at, width) }
    }

    /// # Safety
    /// The CPU has the vector feature this function enables.
    #[cfg_attr(target_arch = "x86_64", target_feature(enable = "ssse3"))]
    #[cfg_attr(target_arch = "aarch64", target_feature(enable = "neon"))]
    unsafe fn advance(&self, window: &[u8], at: &mut usize, width: usize) -> Option<Range<usize>> {
        while let Some(span) = window.get(*at..*at + BLOCK + width - 1) {
            let found = self.candidates(span);
            let block = *at;
            *at += BLOCK;
            if found != 0 {
                let first = (found.trailing_zeros() / BITS) as usize;
                let last = (found.ilog2() / BITS) as usize;
                return Some(block + first..block + last + width);
            }
        }
        None
    }

    /// Bit `i * BITS` is set if a prefix may start at `span[i]`. `span` holds a block
    /// of starts followed by the other bytes of their prefixes.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "ssse3")]
    fn candidates(&self, span: &[u8]) -> u64 {
        use core::arch::x86_64::{
            _mm_and_si128, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8,
            _mm_setzero_si128, _mm_shuffle_epi8, _mm_srli_epi16,
        };
        // SAFETY: `block` is sixteen readable bytes.
        let load = |block: &[u8; BLOCK]| unsafe { _mm_loadu_si128(block.as_ptr().cast()) };
        let nibble = _mm_set1_epi8(0x0f);
        let mut live = _mm_set1_epi8(-1);
        for test in &self.tests[..self.count] {
            let bytes = load(span[test.offset..].first_chunk().expect("a block"));
            let low = _mm_shuffle_epi8(load(&test.low), _mm_and_si128(bytes, nibble));
            let high = _mm_shuffle_epi8(
                load(&test.high),
                _mm_and_si128(_mm_srli_epi16::<4>(bytes), nibble),
            );
            live = _mm_and_si128(live, _mm_and_si128(low, high));
        }
        let dead = _mm_movemask_epi8(_mm_cmpeq_epi8(live, _mm_setzero_si128()));
        u64::from(!dead.cast_unsigned() & 0xffff)
    }

    /// Bit `i * BITS` is set if a prefix may start at `span[i]`. `span` holds a block
    /// of starts followed by the other bytes of their prefixes.
    #[cfg(target_arch = "aarch64")]
    #[target_feature(enable = "neon")]
    fn candidates(&self, span: &[u8]) -> u64 {
        use core::arch::aarch64::{
            vandq_u8, vdupq_n_u8, vget_lane_u64, vld1q_u8, vqtbl1q_u8, vreinterpret_u64_u8,
            vreinterpretq_u16_u8, vshrn_n_u16, vshrq_n_u8, vtstq_u8,
        };
        // SAFETY: `block` is sixteen readable bytes.
        let load = |block: &[u8; BLOCK]| unsafe { vld1q_u8(block.as_ptr()) };
        let mut live = vdupq_n_u8(u8::MAX);
        for test in &self.tests[..self.count] {
            let bytes = load(span[test.offset..].first_chunk().expect("a block"));
            let low = vqtbl1q_u8(load(&test.low), vandq_u8(bytes, vdupq_n_u8(0x0f)));
            let high = vqtbl1q_u8(load(&test.high), vshrq_n_u8::<4>(bytes));
            live = vandq_u8(live, vandq_u8(low, high));
        }
        // Four bits per byte: the narrowing shift keeps the middle of each 16-bit lane.
        vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(
            vtstq_u8(live, live),
        ))))
    }

    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    fn candidates(&self, _span: &[u8]) -> u64 {
        unreachable!("`new` builds no sieve for this target")
    }
}
