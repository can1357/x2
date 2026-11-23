//! Shared JSON lexical kernels for the JavaScript and Python runtimes.

pub mod number;

/// Entries of a scanner's key cache: half as many pairs, a key being in either slot of its
/// pair.
pub const KEY_SLOTS: usize = 64;

/// The longest key, in bytes, the key cache holds: the cache lives as long as its scanner.
pub const KEY_CACHED: usize = 64;

/// Whether a code point is JSON whitespace.
pub const fn is_whitespace(c: u32) -> bool {
    matches!(c, 0x20 | 0x09 | 0x0a | 0x0d)
}

/// Bit `i` is set when byte `i` of `block` is not JSON whitespace.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn non_whitespace(block: &[u8; 16]) -> u32 {
    use core::arch::x86_64::{
        _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128, _mm_set1_epi8,
    };
    // SAFETY: SSE2 is part of every x86-64 target, and `block` is sixteen readable bytes.
    let whitespace = unsafe {
        let bytes = _mm_loadu_si128(block.as_ptr().cast());
        let equals = |byte: u8| _mm_cmpeq_epi8(bytes, _mm_set1_epi8(byte.cast_signed()));
        _mm_movemask_epi8(_mm_or_si128(
            _mm_or_si128(equals(b' '), equals(b'\n')),
            _mm_or_si128(equals(b'\r'), equals(b'\t')),
        ))
    };
    !whitespace.cast_unsigned() & 0xffff
}

/// Bits `4 * i .. 4 * i + 4` are set when byte `i` of `block` is not JSON whitespace.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn non_whitespace(block: &[u8; 16]) -> u64 {
    use core::arch::aarch64::{
        vceqq_u8, vdupq_n_u8, vget_lane_u64, vld1q_u8, vorrq_u8, vreinterpret_u64_u8,
        vreinterpretq_u16_u8, vshrn_n_u16,
    };
    // SAFETY: NEON is part of every AArch64 target, and `block` is sixteen readable bytes.
    let whitespace = unsafe {
        let bytes = vld1q_u8(block.as_ptr());
        let equals = |byte: u8| vceqq_u8(bytes, vdupq_n_u8(byte));
        let found = vorrq_u8(
            vorrq_u8(equals(b' '), equals(b'\n')),
            vorrq_u8(equals(b'\r'), equals(b'\t')),
        );
        // Four bits per byte: the narrowing shift keeps the middle of each 16-bit lane.
        vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(
            found,
        ))))
    };
    !whitespace
}

/// The index of the first non-whitespace byte of `bytes` at or after `index`, sixteen bytes
/// at a time: indented documents put long runs of spaces between tokens.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub fn skip_whitespace_run(bytes: &[u8], mut index: usize) -> usize {
    /// Mask bits [`non_whitespace`] reports per byte.
    const BITS: u32 = if cfg!(target_arch = "x86_64") { 1 } else { 4 };
    while let Some(block) = bytes.get(index..).and_then(<[u8]>::first_chunk::<16>) {
        let other = non_whitespace(block);
        if other != 0 {
            return index + (other.trailing_zeros() / BITS) as usize;
        }
        index += 16;
    }
    while index < bytes.len() && is_whitespace(u32::from(bytes[index])) {
        index += 1;
    }
    index
}

/// The index of the first non-whitespace byte of `bytes` at or after `index`.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn skip_whitespace_run(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() && is_whitespace(u32::from(bytes[index])) {
        index += 1;
    }
    index
}

/// The first slot of the key cache for the key whose bytes are `body`; the other one is
/// `slot ^ 1`.
pub fn key_slot(body: &[u8]) -> usize {
    let word = |chunk: &[u8]| {
        let mut bytes = [0; 8];
        bytes[..chunk.len()].copy_from_slice(chunk);
        u64::from_le_bytes(bytes)
    };
    let head = word(&body[..body.len().min(8)]);
    let tail = word(&body[body.len().saturating_sub(8)..]);
    let mixed =
        (head ^ tail.rotate_left(29) ^ body.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (mixed >> (64 - KEY_SLOTS.trailing_zeros())) as usize
}

/// Unescaped body of a narrow JSON string, excluding its closing quote.
pub fn plain_body(bytes: &[u8], start: usize, strict: bool) -> Option<&[u8]> {
    let rest = bytes.get(start..)?;
    for (length, &byte) in rest.iter().enumerate() {
        if byte == b'"' {
            return Some(&rest[..length]);
        }
        if byte == b'\\' || (byte < 0x20 && strict) {
            return None;
        }
    }
    None
}

/// `S_CHAR`: printable ASCII that needs no escape.
pub const fn plain(c: u32) -> bool {
    c >= 0x20 && c <= 0x7e && c != b'\\' as u32 && c != b'"' as u32
}

/// The two-character escape of `c`, if it has one.
pub const fn short_escape(c: u32) -> Option<u8> {
    match c {
        0x5c => Some(b'\\'),
        0x22 => Some(b'"'),
        0x08 => Some(b'b'),
        0x0c => Some(b'f'),
        0x0a => Some(b'n'),
        0x0d => Some(b'r'),
        0x09 => Some(b't'),
        _ => None,
    }
}

/// Visit plain ASCII runs and the intervening bytes (control, non-ASCII or escaped).
#[inline]
pub fn narrow_runs(bytes: &[u8], mut emit: impl FnMut(&str, Option<u8>)) {
    let mut start = 0;
    for (i, &byte) in bytes.iter().enumerate() {
        if !plain(u32::from(byte)) {
            // SAFETY: plain only accepts printable ASCII.
            emit(unsafe { std::str::from_utf8_unchecked(&bytes[start..i]) }, Some(byte));
            start = i + 1;
        }
    }
    // SAFETY: every byte in the remaining run passed plain.
    emit(unsafe { std::str::from_utf8_unchecked(&bytes[start..]) }, None);
}

/// Per-encode cache for a finite number's shortest spelling. Its caller supplies the
/// language's formatting rule. Signed zeros must occupy distinguishable entries.
/// A binary64 needs at most 25 bytes in either Python's or JS's spelling.
#[derive(Clone, Copy)]
struct Spelling {
    bits: u64,
    bytes: [u8; 32],
    len: u8,
}

/// Bounded scratch for repeated binary64 values in numeric data sets.
pub struct NumberSpellings {
    entries: [std::mem::MaybeUninit<Spelling>; 64],
    occupied: u64,
    misses: u8,
    bypass: u16,
}

impl Default for NumberSpellings {
    fn default() -> Self {
        Self { entries: [std::mem::MaybeUninit::uninit(); 64], occupied: 0, misses: 0, bypass: 0 }
    }
}

impl NumberSpellings {
    /// High-entropy numeric streams cost more to cache than to format directly.
    /// Occasionally retry the cache in case a later part of the document repeats.
    #[inline]
    pub fn enabled(&mut self) -> bool {
        if self.bypass == 0 { true } else { self.bypass -= 1; false }
    }

    /// Get one spelling, filling the entry only on a miss.
    #[inline]
    pub fn get(&mut self, f: f64, format: impl FnOnce(f64, &mut [u8; 32]) -> usize) -> &str {
        let bits = f.to_bits();
        let hash = (bits ^ (bits >> 32)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let i = (hash >> 58) as usize;
        let bit = 1u64 << i;
        let slot = &mut self.entries[i];
        let entry = if self.occupied & bit == 0 {
            self.occupied |= bit;
            slot.write(Spelling { bits: 0, bytes: [0; 32], len: 0 })
        } else {
            // SAFETY: the bit is set only when slot.write initialized this entry.
            unsafe { slot.assume_init_mut() }
        };
        if entry.bits != bits || entry.len == 0 {
            entry.len = format(f, &mut entry.bytes) as u8;
            entry.bits = bits;
            self.misses += 1;
            if self.misses == 64 {
                self.misses = 0;
                self.bypass = 1024;
            }
        } else { self.misses = 0; }
        std::str::from_utf8(&entry.bytes[..usize::from(entry.len)]).expect("ASCII decimal")
    }
}

/// Shortest ECMAScript spelling of a finite, nonzero Number.
pub fn js_decimal(f: f64, out: &mut [u8; 64]) -> &str {
    use std::io::Write;
    let mut buffer = zmij::Buffer::new();
    let raw = buffer.format_finite(f);
    let text = raw.trim_end_matches(".0");
    let (mantissa, exp) = text.split_once('e').unwrap_or((text, ""));
    if exp.is_empty() {
        // zmij's entire fixed-notation range lies inside ECMAScript's.
        out[..text.len()].copy_from_slice(text.as_bytes());
        return std::str::from_utf8(&out[..text.len()]).expect("ASCII decimal");
    }
    let exponent: i32 = exp.parse().expect("decimal exponent");
    let mut dst = &mut out[..];
    if !(-6..21).contains(&exponent) {
        write!(dst, "{mantissa}e{exponent:+}").expect("64 byte decimal buffer");
    } else {
        let mag = mantissa.strip_prefix('-').unwrap_or(mantissa);
        if f.is_sign_negative() { dst.write_all(b"-").unwrap(); }
        if exponent < 0 {
            dst.write_all(b"0.").unwrap();
            dst.write_all(&[b'0'; 6][..(-1 - exponent) as usize]).unwrap();
        }
        let mut n = 0;
        for digit in mag.bytes().filter(|&c| c != b'.') {
            if exponent >= 0 && n == exponent + 1 { dst.write_all(b".").unwrap(); }
            dst.write_all(&[digit]).unwrap();
            n += 1;
        }
        if exponent >= n { dst.write_all(&[b'0'; 21][..(1 + exponent - n) as usize]).unwrap(); }
    }
    let len = 64 - dst.len();
    std::str::from_utf8(&out[..len]).expect("ASCII decimal")
}

#[cfg(test)]
mod tests {
    use super::js_decimal;

    #[test]
    fn javascript_decimal_cutoffs_and_ties() {
        for (value, expected) in [
            (1.0, "1"), (1e-7, "1e-7"), (1e-6, "0.000001"),
            (1.25e-6, "0.00000125"), (-1e20, "-100000000000000000000"),
            (1e21, "1e+21"), (f64::from_bits(1), "5e-324"),
            (1_000_000_000_000_000_128.0, "1000000000000000100"),
            (1_000_000_000_000_000.2, "1000000000000000.2"),
        ] {
            assert_eq!(js_decimal(value, &mut [0; 64]), expected);
        }
    }
}
