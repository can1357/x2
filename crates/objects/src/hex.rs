//! Lowercase hex encoding of bytes, sixteen at a time.
//!
//! One kernel serves every encoder whose digits are lowercase without separators:
//! `bytes.hex()`, `bytearray.hex()`, `binascii.hexlify`/`b2a_hex`, node's
//! `Buffer#toString('hex')` and `Uint8Array#toHex`. On AArch64 a table lookup (`TBL`) maps
//! both nibbles of sixteen bytes and an interleaving store writes the 32 digits; on x86-64
//! SSE2 (part of every x86-64 target) computes the digits arithmetically. Other targets,
//! and the tail of fewer than sixteen bytes, use a 256-entry pair table.

/// The lowercase digits.
pub const LOWER_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// The two lowercase digits of every byte.
static PAIRS: [[u8; 2]; 256] = {
    let mut pairs = [[0; 2]; 256];
    let mut byte = 0;
    while byte < 256 {
        pairs[byte] = [LOWER_DIGITS[byte >> 4], LOWER_DIGITS[byte & 15]];
        byte += 1;
    }
    pairs
};

/// Writes the lowercase hex digits of `src` into `out`, two per byte, high nibble first.
///
/// # Panics
/// When `out` is not exactly twice as long as `src`.
#[inline]
pub fn encode_lower(src: &[u8], out: &mut [u8]) {
    assert_eq!(out.len(), src.len() * 2, "two hex digits per byte");
    let done = encode_blocks(src, out);
    for (pair, &byte) in out[done * 2..]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(&src[done..])
    {
        *pair = PAIRS[usize::from(byte)];
    }
}

/// The lowercase hex digits of `src` as a new vector.
pub fn lower(src: &[u8]) -> Vec<u8> {
    let mut out = vec![0; src.len() * 2];
    encode_lower(src, &mut out);
    out
}

/// Encodes the whole sixteen-byte blocks of `src`; returns how many bytes it encoded.
#[cfg(target_arch = "aarch64")]
#[inline]
fn encode_blocks(src: &[u8], out: &mut [u8]) -> usize {
    use core::arch::aarch64::{
        uint8x16x2_t, vandq_u8, vdupq_n_u8, vld1q_u8, vqtbl1q_u8, vshrq_n_u8, vst2q_u8,
    };
    let (blocks, _) = src.as_chunks::<16>();
    let (targets, _) = out.as_chunks_mut::<32>();
    // SAFETY: NEON is part of every AArch64 target; each load reads one 16-byte block and
    // each interleaving store writes one 32-byte block of `out`.
    unsafe {
        let table = vld1q_u8(LOWER_DIGITS.as_ptr());
        let nibble = vdupq_n_u8(15);
        for (block, target) in blocks.iter().zip(targets) {
            let bytes = vld1q_u8(block.as_ptr());
            let high = vqtbl1q_u8(table, vshrq_n_u8::<4>(bytes));
            let low = vqtbl1q_u8(table, vandq_u8(bytes, nibble));
            vst2q_u8(target.as_mut_ptr(), uint8x16x2_t(high, low));
        }
    }
    blocks.len() * 16
}

/// Encodes the whole sixteen-byte blocks of `src`; returns how many bytes it encoded.
#[cfg(target_arch = "x86_64")]
#[inline]
fn encode_blocks(src: &[u8], out: &mut [u8]) -> usize {
    use core::arch::x86_64::{
        __m128i, _mm_add_epi8, _mm_and_si128, _mm_cmpgt_epi8, _mm_loadu_si128, _mm_set1_epi8,
        _mm_srli_epi16, _mm_storeu_si128, _mm_unpackhi_epi8, _mm_unpacklo_epi8,
    };
    let (blocks, _) = src.as_chunks::<16>();
    let (targets, _) = out.as_chunks_mut::<32>();
    // SAFETY: SSE2 is part of every x86-64 target; each load reads one 16-byte block and the
    // two stores write the 32 bytes of one block of `out`.
    unsafe {
        let mask = _mm_set1_epi8(15);
        let nine = _mm_set1_epi8(9);
        let zero = _mm_set1_epi8(b'0'.cast_signed());
        let letters = _mm_set1_epi8((b'a' - b'0' - 10).cast_signed());
        // A nibble `n` becomes `'0' + n`, plus the gap to `'a'` when it exceeds 9.
        let digits = |nibbles: __m128i| {
            let above = _mm_and_si128(_mm_cmpgt_epi8(nibbles, nine), letters);
            _mm_add_epi8(_mm_add_epi8(nibbles, zero), above)
        };
        for (block, target) in blocks.iter().zip(targets) {
            let bytes = _mm_loadu_si128(block.as_ptr().cast());
            let high = digits(_mm_and_si128(_mm_srli_epi16::<4>(bytes), mask));
            let low = digits(_mm_and_si128(bytes, mask));
            let out = target.as_mut_ptr().cast::<__m128i>();
            _mm_storeu_si128(out, _mm_unpacklo_epi8(high, low));
            _mm_storeu_si128(out.add(1), _mm_unpackhi_epi8(high, low));
        }
    }
    blocks.len() * 16
}

/// Encodes nothing in blocks: the pair table handles every byte.
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
#[inline]
const fn encode_blocks(_: &[u8], _: &mut [u8]) -> usize {
    0
}

#[cfg(test)]
mod tests {
    use super::lower;

    /// Every byte value, at every position of a block and of the scalar tail.
    #[test]
    fn matches_formatted_digits_across_blocks_and_tails() {
        for length in [0, 1, 15, 16, 17, 31, 32, 33, 256 + 7] {
            let src: Vec<u8> = (0..length).map(|i| (i * 37 + 11) as u8).collect();
            let expected: String = src.iter().map(|byte| format!("{byte:02x}")).collect();
            assert_eq!(lower(&src), expected.as_bytes(), "length {length}");
        }
        let all: Vec<u8> = (0..=255).collect();
        let expected: String = all.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(lower(&all), expected.as_bytes());
    }
}
