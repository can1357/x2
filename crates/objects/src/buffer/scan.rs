//! Vectorized search for one value among the native-endian words of 1, 2, 4 or 8 bytes of a
//! buffer: Python `array.index`, the `%TypedArray%.prototype` searches and their compiled forms.
//!
//! Storage need not be aligned and no read leaves the window. One-byte words with every bit
//! compared go to `memchr`. The other searches compare four 16-byte vectors per step (NEON
//! on little-endian aarch64, SSE2 on x86-64) and finish with one vector that overlaps words
//! already rejected; other targets and windows under 16 bytes compare word by word.

/// The words a search accepts: those `w` with `w & mask == bits`, the word zero-extended to
/// 64 bits. A mask without the sign bit makes a float search accept both zeros.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Probe {
    /// The accepted bits under `mask`.
    pub bits: u64,
    /// The bits compared.
    pub mask: u64,
}

impl Probe {
    /// Accepts the words equal to `bits`.
    pub const fn exact(bits: u64) -> Self {
        Self { bits, mask: u64::MAX }
    }

    /// The probe restricted to `N`-byte words; `None` when no such word can match.
    fn fit<const N: usize>(self) -> Option<Self> {
        let mask = self.mask & (u64::MAX >> (64 - 8 * N));
        (self.bits & !mask == 0).then_some(Self { bits: self.bits, mask })
    }

    fn accepts<const N: usize>(self, word: &[u8; N]) -> bool {
        let mut bytes = [0; 8];
        if cfg!(target_endian = "little") {
            bytes[..N].copy_from_slice(word);
        } else {
            bytes[8 - N..].copy_from_slice(word);
        }
        u64::from_ne_bytes(bytes) & self.mask == self.bits
    }
}

/// The index of the first word of `words` that `probe` accepts.
#[inline]
pub fn position<const N: usize>(words: &[[u8; N]], probe: Probe) -> Option<usize> {
    const { assert!(matches!(N, 1 | 2 | 4 | 8)) };
    let probe = probe.fit::<N>()?;
    if N == 1 && probe.mask == 0xff {
        return memchr::memchr(probe.bits as u8, words.as_flattened());
    }
    #[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
    if size_of_val(words) >= 16 {
        return vector::forward::<N>(words.as_flattened(), probe).map(|at| at / N);
    }
    words.iter().position(|word| probe.accepts(word))
}

/// The index of the last word of `words` that `probe` accepts.
#[inline]
pub fn rposition<const N: usize>(words: &[[u8; N]], probe: Probe) -> Option<usize> {
    const { assert!(matches!(N, 1 | 2 | 4 | 8)) };
    let probe = probe.fit::<N>()?;
    if N == 1 && probe.mask == 0xff {
        return memchr::memrchr(probe.bits as u8, words.as_flattened());
    }
    #[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
    if size_of_val(words) >= 16 {
        return vector::backward::<N>(words.as_flattened(), probe).map(|at| at / N);
    }
    words.iter().rposition(|word| probe.accepts(word))
}

#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
mod vector {
    #[cfg(target_arch = "aarch64")]
    use core::arch::aarch64::{
        uint8x16_t as V, vandq_u8, vceqq_u8, vceqq_u16, vceqq_u32, vceqq_u64, vget_lane_u64,
        vld1q_u8, vorrq_u8, vreinterpret_u64_u8, vreinterpretq_u8_u16, vreinterpretq_u8_u32,
        vreinterpretq_u8_u64, vreinterpretq_u16_u8, vreinterpretq_u32_u8, vreinterpretq_u64_u8,
        vshrn_n_u16,
    };
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::{
        __m128i as V, _mm_and_si128, _mm_cmpeq_epi8, _mm_cmpeq_epi16, _mm_cmpeq_epi32,
        _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128, _mm_shuffle_epi32,
    };

    use super::Probe;

    /// Mask bits per byte of a vector ([`mask`]).
    #[cfg(target_arch = "aarch64")]
    const SCALE: u32 = 4;
    #[cfg(target_arch = "x86_64")]
    const SCALE: u32 = 1;

    /// Loads 16 bytes.
    ///
    /// # Safety
    /// `at..at + 16` is readable.
    #[inline(always)]
    unsafe fn load(at: *const u8) -> V {
        // SAFETY: the caller's range; both loads accept any alignment.
        #[cfg(target_arch = "aarch64")]
        return unsafe { vld1q_u8(at) };
        // SAFETY: as above.
        #[cfg(target_arch = "x86_64")]
        return unsafe { _mm_loadu_si128(at.cast()) };
    }

    /// The low `N` bytes of `bits` in every word of a vector.
    #[inline(always)]
    fn splat<const N: usize>(bits: u64) -> V {
        let word = bits.to_le_bytes();
        let lanes: [u8; 16] = core::array::from_fn(|i| word[i % N]);
        // SAFETY: a 16-byte local.
        unsafe { load(lanes.as_ptr()) }
    }

    #[inline(always)]
    fn and(a: V, b: V) -> V {
        // SAFETY: NEON and SSE2 are baseline features of their targets; this one compiles.
        unsafe {
            #[cfg(target_arch = "aarch64")]
            return vandq_u8(a, b);
            #[cfg(target_arch = "x86_64")]
            return _mm_and_si128(a, b);
        }
    }

    #[inline(always)]
    fn or(a: V, b: V) -> V {
        // SAFETY: as in `and`.
        unsafe {
            #[cfg(target_arch = "aarch64")]
            return vorrq_u8(a, b);
            #[cfg(target_arch = "x86_64")]
            return _mm_or_si128(a, b);
        }
    }

    /// All ones in each `N`-byte word where `a` and `b` agree.
    #[inline(always)]
    fn eq<const N: usize>(a: V, b: V) -> V {
        // SAFETY: as in `and`.
        unsafe {
            #[cfg(target_arch = "aarch64")]
            return match N {
                1 => vceqq_u8(a, b),
                2 => vreinterpretq_u8_u16(vceqq_u16(vreinterpretq_u16_u8(a), vreinterpretq_u16_u8(b))),
                4 => vreinterpretq_u8_u32(vceqq_u32(vreinterpretq_u32_u8(a), vreinterpretq_u32_u8(b))),
                _ => vreinterpretq_u8_u64(vceqq_u64(vreinterpretq_u64_u8(a), vreinterpretq_u64_u8(b))),
            };
            #[cfg(target_arch = "x86_64")]
            return match N {
                1 => _mm_cmpeq_epi8(a, b),
                2 => _mm_cmpeq_epi16(a, b),
                4 => _mm_cmpeq_epi32(a, b),
                // SSE2 has no 64-bit compare: both halves must agree.
                _ => {
                    let halves = _mm_cmpeq_epi32(a, b);
                    _mm_and_si128(halves, _mm_shuffle_epi32::<0b10_11_00_01>(halves))
                }
            };
        }
    }

    /// [`SCALE`] bits per byte of `v`, from the first byte up, set for the bytes that are all
    /// ones (each byte of `v` is all ones or zero).
    #[inline(always)]
    fn mask(v: V) -> u64 {
        // SAFETY: as in `and`.
        unsafe {
            #[cfg(target_arch = "aarch64")]
            return vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(v))));
            #[cfg(target_arch = "x86_64")]
            return u64::from(_mm_movemask_epi8(v).cast_unsigned());
        }
    }

    /// The byte offset of the first word `probe` accepts in `bytes`, whole `N`-byte words
    /// of at least 16 bytes.
    #[inline(always)]
    pub(super) fn forward<const N: usize>(bytes: &[u8], probe: Probe) -> Option<usize> {
        let (bits, keep) = (splat::<N>(probe.bits), splat::<N>(probe.mask));
        let base = bytes.as_ptr();
        // SAFETY: every caller passes `at` with `at + 16 <= bytes.len()`.
        let test = |at: usize| eq::<N>(and(unsafe { load(base.add(at)) }, keep), bits);
        let first = |m: u64| (m.trailing_zeros() / SCALE) as usize;
        let mut at = 0;
        while at + 64 <= bytes.len() {
            let vectors = [test(at), test(at + 16), test(at + 32), test(at + 48)];
            let [a, b, c, d] = vectors;
            if mask(or(or(a, b), or(c, d))) != 0 {
                for (k, v) in vectors.into_iter().enumerate() {
                    let m = mask(v);
                    if m != 0 {
                        return Some(at + 16 * k + first(m));
                    }
                }
            }
            at += 64;
        }
        while at + 16 <= bytes.len() {
            let m = mask(test(at));
            if m != 0 {
                return Some(at + first(m));
            }
            at += 16;
        }
        if at == bytes.len() {
            return None;
        }
        // The last vector's words before `at` were rejected: any hit lies at or after it.
        let last = bytes.len() - 16;
        let m = mask(test(last));
        (m != 0).then(|| last + first(m))
    }

    /// As [`forward`], for the last accepted word.
    #[inline(always)]
    pub(super) fn backward<const N: usize>(bytes: &[u8], probe: Probe) -> Option<usize> {
        let (bits, keep) = (splat::<N>(probe.bits), splat::<N>(probe.mask));
        let base = bytes.as_ptr();
        // SAFETY: every caller passes `at` with `at + 16 <= bytes.len()`.
        let test = |at: usize| eq::<N>(and(unsafe { load(base.add(at)) }, keep), bits);
        // The last byte of the last accepted word; dividing by `N` still finds that word.
        let last = |m: u64| (m.ilog2() / SCALE) as usize;
        let mut end = bytes.len();
        while end >= 64 {
            let at = end - 64;
            let vectors = [test(at), test(at + 16), test(at + 32), test(at + 48)];
            let [a, b, c, d] = vectors;
            if mask(or(or(a, b), or(c, d))) != 0 {
                for (k, v) in vectors.into_iter().enumerate().rev() {
                    let m = mask(v);
                    if m != 0 {
                        return Some(at + 16 * k + last(m));
                    }
                }
            }
            end = at;
        }
        while end >= 16 {
            end -= 16;
            let m = mask(test(end));
            if m != 0 {
                return Some(end + last(m));
            }
        }
        if end == 0 {
            return None;
        }
        // The first vector's words from `end` on were rejected: any hit lies before it.
        let m = mask(test(0));
        (m != 0).then(|| last(m))
    }
}

#[cfg(test)]
mod tests {
    use super::{Probe, position, rposition};

    /// Every window of a buffer with hits at chosen words, against a word-by-word scan, for
    /// all lengths around the vector and block sizes and every start alignment.
    fn agrees<const N: usize>() {
        let hits = [0usize, 3, 15, 16, 17, 40, 63, 64, 65, 100, 127, 130];
        let words = 140;
        let needle = 0xa5c3_19e7_4b2d_8f61u64 & (u64::MAX >> (64 - 8 * N));
        for &hit in &hits {
            for &other in &hits {
                let mut storage = vec![0u8; words * N + 1];
                for (i, byte) in storage.iter_mut().enumerate() {
                    *byte = (i * 7 + 3) as u8;
                }
                for at in [hit, other] {
                    let word = needle.to_ne_bytes();
                    let bytes = if cfg!(target_endian = "little") { &word[..N] } else { &word[8 - N..] };
                    storage[1 + at * N..1 + (at + 1) * N].copy_from_slice(bytes);
                }
                // Offset by one byte: the words are unaligned.
                let all = storage[1..].as_chunks::<N>().0;
                for start in [0, 1, 5, 16] {
                    for end in start..=words.min(start + 80) {
                        let window = &all[start..end];
                        let probe = Probe::exact(needle);
                        let expect = window.iter().position(|w| probe.accepts(w));
                        assert_eq!(position(window, probe), expect, "N={N} hit={hit},{other} {start}..{end}");
                        let expect = window.iter().rposition(|w| probe.accepts(w));
                        assert_eq!(rposition(window, probe), expect, "N={N} hit={hit},{other} {start}..{end}");
                    }
                }
            }
        }
    }

    #[test]
    fn vector_searches_agree_with_a_word_scan() {
        agrees::<1>();
        agrees::<2>();
        agrees::<4>();
        agrees::<8>();
    }

    #[test]
    fn masks_and_bits_wider_than_the_word() {
        let zeros = [0.0f64, 1.0, -0.0, 2.0, 0.0].map(f64::to_ne_bytes);
        let zero = Probe { bits: 0, mask: !(1 << 63) };
        assert_eq!((position(&zeros, zero), rposition(&zeros, zero)), (Some(0), Some(4)));
        let negative = Probe::exact((-0.0f64).to_bits());
        assert_eq!((position(&zeros, negative), rposition(&zeros, negative)), (Some(2), Some(2)));
        let bytes = [[0x80u8]; 20];
        assert_eq!(position(&bytes, Probe { bits: 0, mask: 0x7f }), Some(0));
        assert_eq!(position(&bytes, Probe::exact(0x180)), None);
        let halves = [0x8000u16.to_ne_bytes(); 20];
        assert_eq!(rposition(&halves, Probe { bits: 0, mask: 0x7fff }), Some(19));
    }
}
