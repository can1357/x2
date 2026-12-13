//! Text in the power-of-two radixes 2, 4, 8, 16 and 32, one digit per `log2(radix)` bits of
//! the magnitude: no division, one pass over the limbs and one over the digits. Digits are
//! printed sixteen at a time in a vector, the rest eight at a time in the bytes of a word.

/// The value of each ASCII digit or letter (either case) in radixes up to 36; 255 otherwise.
static DIGIT_VALUE: [u8; 256] = {
    let mut table = [u8::MAX; 256];
    let mut c = 0;
    while c < 256 {
        table[c] = match c as u8 {
            d @ b'0'..=b'9' => d - b'0',
            d @ b'a'..=b'z' => d - b'a' + 10,
            d @ b'A'..=b'Z' => d - b'A' + 10,
            _ => u8::MAX,
        };
        c += 1;
    }
    table
};

/// Bits per digit when `radix` is a power of two from 2 to 32.
#[inline]
pub(crate) const fn digit_bits(radix: u32) -> Option<u32> {
    match radix {
        2 | 4 | 8 | 16 | 32 => Some(radix.trailing_zeros()),
        _ => None,
    }
}

/// Digits of a normalized magnitude (`[]` for zero, which has the one digit `0`).
#[inline]
pub(crate) fn digit_count(limbs: &[u64], bits: u32) -> usize {
    let width = limbs.last().map_or(0, |&top| (limbs.len() as u64) * 64 - u64::from(top.leading_zeros()));
    (width.div_ceil(u64::from(bits)) as usize).max(1)
}

/// Writes the lowercase digits of `limbs` (least significant first), most significant digit
/// first, into all of `out`: the low `out.len()` digits, which must cover the magnitude
/// ([`digit_count`] digits print it without leading zeros).
pub(crate) fn write(limbs: &[u64], bits: u32, out: &mut [u8]) {
    match bits {
        1 => write_bits::<1>(limbs, out),
        2 => write_bits::<2>(limbs, out),
        3 => write_bits::<3>(limbs, out),
        4 => write_bits::<4>(limbs, out),
        5 => write_bits::<5>(limbs, out),
        _ => unreachable!("digit width"),
    }
}

/// [`write`] for `BITS`-bit digits: sixteen per vector ([`blocks`]) from the low end while
/// whole source blocks are in reach, the rest eight per word ([`ascii8`]).
fn write_bits<const BITS: usize>(limbs: &[u64], out: &mut [u8]) {
    let done = blocks::<BITS>(limbs, out);
    let rest = out.len() - done;
    let mut runs = out[..rest].rchunks_exact_mut(8);
    let mut offset = done * BITS;
    for run in &mut runs {
        let run: &mut [u8; 8] = run.try_into().expect("run of eight digits");
        // Big-endian: the most significant digit first.
        *run = ascii8::<BITS>(bits_at(limbs, offset)).to_be_bytes();
        offset += 8 * BITS;
    }
    let rest = runs.into_remainder();
    if !rest.is_empty() {
        let len = rest.len();
        rest.copy_from_slice(&ascii8::<BITS>(bits_at(limbs, offset)).to_be_bytes()[8 - len..]);
    }
}

/// The lowercase digits of radixes up to 32.
#[cfg(target_arch = "aarch64")]
const DIGITS: &[u8; 32] = b"0123456789abcdefghijklmnopqrstuv";

/// Where each of sixteen `bits`-bit digits sits in the `2 * bits` source bytes of a block,
/// for output byte `i` (the most significant digit first): the two bytes holding digit
/// `15 - i` as the halfword lane `i` (lanes 0-7 in the first table, 8-15 in the second),
/// and the right shift that brings it to the lane's low bits.
#[cfg(target_arch = "aarch64")]
const fn gather(bits: usize) -> ([[u8; 16]; 2], [[i16; 8]; 2]) {
    let mut index = [[0; 16]; 2];
    let mut shift = [[0; 8]; 2];
    let mut i = 0;
    while i < 16 {
        let bit = (15 - i) * bits;
        let (half, lane) = (i / 8, i % 8);
        index[half][2 * lane] = (bit / 8) as u8;
        index[half][2 * lane + 1] = (bit / 8 + 1) as u8;
        shift[half][lane] = -((bit % 8) as i16);
        i += 1;
    }
    (index, shift)
}

/// Writes the low digits of `out` sixteen at a time, each block from the `2 * BITS` bytes of
/// `limbs` it covers (byte aligned: sixteen digits are whole bytes) through a byte gather,
/// per-lane shifts and a 32-entry digit table; returns how many digits it wrote. A block
/// loads sixteen source bytes, so the top few stay for the caller.
#[cfg(target_arch = "aarch64")]
fn blocks<const BITS: usize>(limbs: &[u64], out: &mut [u8]) -> usize {
    use core::arch::aarch64::{
        uint8x16x2_t, vandq_u16, vcombine_u8, vdupq_n_u16, vld1q_s16, vld1q_u8, vmovn_u16,
        vqtbl1q_u8, vqtbl2q_u8, vreinterpretq_u16_u8, vshlq_u16, vst1q_u8,
    };
    let (index, shift) = const { gather(BITS) };
    let (bytes, n) = (limbs.len() * 8, out.len());
    let mut count = 0;
    // SAFETY: NEON is part of every AArch64 target; each load reads sixteen bytes inside the
    // limbs (`2 * BITS * count + 16 <= bytes`, little-endian limbs are their bytes in order)
    // and each store writes sixteen bytes inside `out`.
    unsafe {
        let source = limbs.as_ptr().cast::<u8>();
        let digits = uint8x16x2_t(vld1q_u8(DIGITS.as_ptr()), vld1q_u8(DIGITS.as_ptr().add(16)));
        let (low_index, high_index) = (vld1q_u8(index[0].as_ptr()), vld1q_u8(index[1].as_ptr()));
        let (low_shift, high_shift) = (vld1q_s16(shift[0].as_ptr()), vld1q_s16(shift[1].as_ptr()));
        let mask = vdupq_n_u16((1 << BITS) - 1);
        while 2 * BITS * count + 16 <= bytes && 16 * (count + 1) <= n {
            let block = vld1q_u8(source.add(2 * BITS * count));
            let low = vshlq_u16(vreinterpretq_u16_u8(vqtbl1q_u8(block, low_index)), low_shift);
            let high = vshlq_u16(vreinterpretq_u16_u8(vqtbl1q_u8(block, high_index)), high_shift);
            let values = vcombine_u8(vmovn_u16(vandq_u16(low, mask)), vmovn_u16(vandq_u16(high, mask)));
            vst1q_u8(out.as_mut_ptr().add(n - 16 * (count + 1)), vqtbl2q_u8(digits, values));
            count += 1;
        }
    }
    16 * count
}

/// No vector blocks off AArch64: [`ascii8`] writes every digit.
#[cfg(not(target_arch = "aarch64"))]
const fn blocks<const BITS: usize>(_: &[u64], _: &mut [u8]) -> usize {
    0
}

/// A mask of the low `width` bits of every `lane`-bit lane of a word.
const fn lanes(width: usize, lane: usize) -> u64 {
    let mut mask = 0;
    let mut at = 0;
    while at < 64 {
        mask |= ((1 << width) - 1) << at;
        at += lane;
    }
    mask
}

/// The lowercase ASCII digits of the low eight `BITS`-bit digits of `window`, digit `k` (from
/// the least significant) in byte `k`: the digits spread to bytes in three halving steps,
/// then `'0' + d`, plus `'a' - '0' - 10` where `d >= 10` (`d + 118` reaches bit 7).
#[inline(always)]
fn ascii8<const BITS: usize>(window: u64) -> u64 {
    let x = window & ((1 << (8 * BITS)) - 1);
    let x = (x & ((1 << (4 * BITS)) - 1)) | (x >> (4 * BITS)) << 32;
    let x = (x & lanes(2 * BITS, 32)) | ((x >> (2 * BITS)) & lanes(2 * BITS, 32)) << 16;
    let x = (x & lanes(BITS, 16)) | ((x >> BITS) & lanes(BITS, 16)) << 8;
    let letters = ((x + 0x7676_7676_7676_7676) >> 7) & 0x0101_0101_0101_0101;
    x + 0x3030_3030_3030_3030 + letters * 39
}

/// The 64 bits of `limbs` from bit `offset` on, zero past the end.
#[inline(always)]
fn bits_at(limbs: &[u64], offset: usize) -> u64 {
    let (word, shift) = (offset / 64, offset % 64);
    let low = limbs.get(word).map_or(0, |&w| w >> shift);
    if shift == 0 {
        low
    } else {
        low | limbs.get(word + 1).map_or(0, |&w| w << (64 - shift))
    }
}

/// Limbs [`parse`] writes for `digits` digits.
#[inline]
pub(crate) const fn parse_capacity(digits: usize, bits: u32) -> usize {
    (digits * bits as usize).div_ceil(64)
}

/// Packs `text`, digits of `bits` bits each, most significant first (letters in either case),
/// into the [`parse_capacity`] limbs at the start of `out`, least significant limb first.
/// Returns whether every byte was such a digit; if not, `out` holds junk.
pub(crate) fn parse(text: &[u8], bits: u32, out: &mut [u64]) -> bool {
    let out = &mut out[..parse_capacity(text.len(), bits)];
    out.fill(0);
    match bits {
        1 => parse_bits::<1, 64>(text, out),
        2 => parse_bits::<2, 32>(text, out),
        3 => parse_bits::<3, 21>(text, out),
        4 => parse_bits::<4, 16>(text, out),
        5 => parse_bits::<5, 12>(text, out),
        _ => unreachable!("digit width"),
    }
}

/// [`parse`] for `BITS`-bit digits into zeroed limbs, `D` digits (as many as fit a limb) at
/// a time.
fn parse_bits<const BITS: usize, const D: usize>(text: &[u8], out: &mut [u64]) -> bool {
    debug_assert_eq!(D, 64 / BITS);
    // The OR of all digit values: below the radix exactly when every digit is (255 marks a
    // byte that is no digit).
    let mut seen = 0;
    let mut runs = text.rchunks_exact(D);
    let mut offset = 0;
    for run in &mut runs {
        let run: &[u8; D] = run.try_into().expect("run of D digits");
        let mut window = 0;
        for (k, &c) in run.iter().rev().enumerate() {
            let value = DIGIT_VALUE[usize::from(c)];
            seen |= value;
            window |= u64::from(value) << (k * BITS);
        }
        deposit(out, offset, window);
        offset += D * BITS;
    }
    let mut window = 0;
    for (k, &c) in runs.remainder().iter().rev().enumerate() {
        let value = DIGIT_VALUE[usize::from(c)];
        seen |= value;
        window |= u64::from(value) << (k * BITS);
    }
    if !runs.remainder().is_empty() {
        deposit(out, offset, window);
    }
    usize::from(seen) >> BITS == 0
}

/// ORs a run of digit bits into the limbs from bit `offset` on. The run lies within the
/// limbs (for valid digits), so the limb after a straddled boundary exists.
#[inline(always)]
fn deposit(out: &mut [u64], offset: usize, window: u64) {
    let (word, shift) = (offset / 64, offset % 64);
    out[word] |= window << shift;
    if shift != 0 && word + 1 < out.len() {
        out[word + 1] |= window >> (64 - shift);
    }
}

#[cfg(test)]
mod tests {
    use num_bigint::BigUint;

    use super::*;

    fn limbs(n: &BigUint) -> Vec<u64> {
        n.iter_u64_digits().collect()
    }

    #[test]
    fn digits_and_limbs_round_trip_against_num_bigint() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut values = vec![BigUint::from(0_u8), BigUint::from(1_u8), BigUint::from(u64::MAX)];
        for len in 1..12 {
            let words: Vec<u32> = (0..2 * len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u32
                })
                .collect();
            values.push(BigUint::from_slice(&words));
            values.push(BigUint::from_slice(&words) >> (seed % 64) as usize);
            values.push((BigUint::from(1_u8) << (64 * len)) - 1_u8);
        }
        for n in &values {
            let words = limbs(n);
            for radix in [2, 4, 8, 16, 32] {
                let bits = digit_bits(radix).unwrap();
                let mut text = vec![0; digit_count(&words, bits)];
                write(&words, bits, &mut text);
                assert_eq!(text, n.to_str_radix(radix).into_bytes(), "{n:x} in radix {radix}");
                for digits in [text.clone(), text.to_ascii_uppercase(), [b"000".as_slice(), &text].concat()] {
                    let mut out = vec![u64::MAX; parse_capacity(digits.len(), bits) + 1];
                    assert!(parse(&digits, bits, &mut out));
                    assert_eq!(out.last(), Some(&u64::MAX), "wrote past the capacity");
                    let mut parsed = out[..out.len() - 1].to_vec();
                    while parsed.last() == Some(&0) {
                        parsed.pop();
                    }
                    assert_eq!(parsed, words, "{n:x} from radix {radix}");
                }
            }
        }
    }

    #[test]
    fn rejects_digits_outside_the_radix() {
        let digits = |text: &[u8], bits| parse(text, bits, &mut vec![0; parse_capacity(text.len(), bits)]);
        let long = |c: u8| [vec![b'1'; 100], vec![c], vec![b'0'; 30]].concat();
        assert!(!digits(b"12g", 4));
        assert!(!digits(b"102", 1));
        assert!(!digits(b"8", 3));
        assert!(digits(b"7", 3));
        assert!(!digits(b"-1", 4));
        assert!(!digits(b"1 ", 4));
        assert!(digits(b"vV", 5));
        assert!(!digits(b"w", 5));
        assert!(digits(&long(b'1'), 1));
        assert!(!digits(&long(b'2'), 1));
        assert!(!digits(&long(0xb1), 4));
        assert!(!digits(&long(b'_'), 5));
    }
}
