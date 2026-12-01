//! Shared JSON lexical kernels for the JavaScript and Python runtimes.

use std::io::{self, Write};

pub mod number;
mod text;

pub use text::{CodeUnit, NUMBER_ROOM, Text, format_i64, write_js_number};

/// Streams a UTF-8 string as a quoted JSON token, without allocating an escaped copy.
///
/// # Errors
/// Propagates errors from `out`.
pub fn write_quoted(out: &mut (impl Write + ?Sized), text: &str) -> io::Result<()> {
    let bytes = text.as_bytes();
    let mut start = 0;
    out.write_all(b"\"")?;
    for (i, &byte) in bytes.iter().enumerate() {
        if byte >= 0x20 && !matches!(byte, b'"' | b'\\') {
            continue;
        }
        out.write_all(&bytes[start..i])?;
        if let Some(escape) = short_escape(u32::from(byte)) {
            out.write_all(&[b'\\', escape])?;
        } else {
            write!(out, "\\u{byte:04x}")?;
        }
        start = i + 1;
    }
    out.write_all(&bytes[start..])?;
    out.write_all(b"\"")
}

/// Entries of a scanner's key cache: half as many pairs, a key being in either slot of its
/// pair.
pub const KEY_SLOTS: usize = 64;

/// The longest key, in bytes, the key cache holds: the cache lives as long as its scanner.
pub const KEY_CACHED: usize = 64;

/// Whether a code point is JSON whitespace.
#[inline]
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
        vandq_u8, vceqq_u8, vdupq_n_u8, vget_lane_u64, vld1q_u8, vqtbl1q_u8,
        vreinterpret_u64_u8, vreinterpretq_u16_u8, vshrn_n_u16,
    };
    // JSON's four whitespace bytes have distinct low nibbles. A full-byte
    // equality rejects every other byte, including NUL (its entry is space).
    const BY_NIBBLE: [u8; 16] = [32, 0, 0, 0, 0, 0, 0, 0, 0, 9, 10, 0, 0, 13, 0, 0];
    // SAFETY: NEON is part of every AArch64 target; both inputs contain 16 bytes.
    let whitespace = unsafe {
        let bytes = vld1q_u8(block.as_ptr());
        let expected = vqtbl1q_u8(vld1q_u8(BY_NIBBLE.as_ptr()), vandq_u8(bytes, vdupq_n_u8(15)));
        let found = vceqq_u8(bytes, expected);
        vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(found))))
    };
    !whitespace
}

/// The index of the first non-whitespace byte of `bytes` at or after `index`, sixteen bytes
/// at a time: indented documents put long runs of spaces between tokens.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline]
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
#[inline]
pub fn skip_whitespace_run(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() && is_whitespace(u32::from(bytes[index])) {
        index += 1;
    }
    index
}

/// Documents shorter than this are scanned without [`Blanks`].
pub const BLANKS_MIN: usize = 128;

/// The JSON whitespace of a one-byte document, one bit per byte, so a gap between tokens is
/// skipped by one lookup ([`Blanks::skip`]) instead of a loop whose exit depends on the gap's
/// length. Empty (every lookup declines) for a short or wide document.
#[derive(Clone, Copy, Default)]
pub struct Blanks<'a> {
    /// Bit `i % 64` of word `i / 64` is set when byte `i` is whitespace; the words end with
    /// at least one past the document, all clear.
    words: &'a [u64],
}

/// The words of storage [`Blanks::build`] needs for a document of `len` bytes.
#[inline]
pub const fn blank_words(len: usize) -> usize {
    len / 64 + 2
}

/// Bit `i` is set when byte `i` of `block` is JSON whitespace.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn blank_mask(block: &[u8; 64]) -> u64 {
    use core::arch::aarch64::{
        vandq_u8, vceqq_u8, vdupq_n_u8, vgetq_lane_u64, vld1q_u8, vpaddq_u8, vqtbl1q_u8,
        vreinterpretq_u64_u8,
    };
    // As `non_whitespace`: the four whitespace bytes have distinct low nibbles.
    const BY_NIBBLE: [u8; 16] = [32, 0, 0, 0, 0, 0, 0, 0, 0, 9, 10, 0, 0, 13, 0, 0];
    const BITS: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];
    // SAFETY: NEON is part of every AArch64 target; `block` holds 64 readable bytes.
    unsafe {
        let table = vld1q_u8(BY_NIBBLE.as_ptr());
        let bits = vld1q_u8(BITS.as_ptr());
        let low = vdupq_n_u8(15);
        let lane = |at: usize| {
            let bytes = vld1q_u8(block.as_ptr().add(at));
            let expected = vqtbl1q_u8(table, vandq_u8(bytes, low));
            vandq_u8(vceqq_u8(bytes, expected), bits)
        };
        // Three rounds of pairwise sums gather each eight lanes' bits into one byte, in
        // order: bytes 0-1 from the first sixteen bytes, 2-3 from the next, and so on.
        let halves = vpaddq_u8(vpaddq_u8(lane(0), lane(16)), vpaddq_u8(lane(32), lane(48)));
        vgetq_lane_u64::<0>(vreinterpretq_u64_u8(vpaddq_u8(halves, halves)))
    }
}

/// Bit `i` is set when byte `i` of `block` is JSON whitespace.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn blank_mask(block: &[u8; 64]) -> u64 {
    use core::arch::x86_64::{
        _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128, _mm_set1_epi8,
    };
    let lane = |at: usize| {
        // SAFETY: SSE2 is part of every x86-64 target; `block` holds 64 readable bytes.
        let mask = unsafe {
            let bytes = _mm_loadu_si128(block.as_ptr().add(at).cast());
            let equals = |byte: u8| _mm_cmpeq_epi8(bytes, _mm_set1_epi8(byte.cast_signed()));
            _mm_movemask_epi8(_mm_or_si128(
                _mm_or_si128(equals(b' '), equals(b'\n')),
                _mm_or_si128(equals(b'\r'), equals(b'\t')),
            ))
        };
        u64::from(mask.cast_unsigned() & 0xffff)
    };
    lane(0) | lane(16) << 16 | lane(32) << 32 | lane(48) << 48
}

/// Bit `i` is set when byte `i` of `block` is JSON whitespace.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline(always)]
fn blank_mask(block: &[u8; 64]) -> u64 {
    block
        .iter()
        .enumerate()
        .fold(0, |mask, (i, &byte)| mask | u64::from(is_whitespace(u32::from(byte))) << i)
}

impl<'a> Blanks<'a> {
    /// The whitespace of `bytes`, written to `words` (at least [`blank_words`] long).
    pub fn build(bytes: &[u8], words: &'a mut [u64]) -> Self {
        let words = &mut words[..blank_words(bytes.len())];
        let (blocks, tail) = bytes.as_chunks::<64>();
        for (word, block) in words.iter_mut().zip(blocks) {
            *word = blank_mask(block);
        }
        words[blocks.len()] = tail.iter().enumerate().fold(0, |mask, (i, &byte)| {
            mask | u64::from(is_whitespace(u32::from(byte))) << i
        });
        words[blocks.len() + 1] = 0;
        Self { words }
    }

    /// Whether lookups decline (no map was built).
    #[inline(always)]
    pub fn is_empty(self) -> bool {
        self.words.is_empty()
    }

    /// The index of the first byte at or after `index` that is not whitespace (the
    /// document's length past its end), for `index` at most the length.
    #[inline(always)]
    pub fn skip(self, index: usize) -> usize {
        let word = index / 64;
        let (Some(&low), Some(&high)) = (self.words.get(word), self.words.get(word + 1)) else {
            return index;
        };
        // The bits from `index` on, two words wide: a gap shorter than 65 bytes ends inside.
        let window = (u128::from(high) << 64 | u128::from(low)) >> (index % 64);
        let run = window.trailing_ones() as usize;
        if run < 128 - index % 64 {
            index + run
        } else {
            self.skip_long(index + run)
        }
    }

    /// [`Self::skip`] past a gap longer than its window, a word at a time.
    #[cold]
    #[inline(never)]
    fn skip_long(self, mut index: usize) -> usize {
        // The clear word after the document ends every run.
        while let Some(&word) = self.words.get(index / 64) {
            let shift = index % 64;
            let run = (word >> shift).trailing_ones() as usize;
            if run < 64 - shift {
                return index + run;
            }
            index += 64 - shift;
        }
        index
    }
}

/// Runs `body` with the [`Blanks`] of the one-byte document `bytes`: empty for one shorter
/// than [`BLANKS_MIN`] or one whose first [`BLANKS_MIN`] bytes hold less than an eighth of
/// whitespace (compact JSON, where tokens rarely have gaps to skip), else built in stack
/// storage up to 4 KiB and on the heap beyond.
#[inline]
pub fn with_blanks<R>(bytes: &[u8], body: impl FnOnce(Blanks<'_>) -> R) -> R {
    const STACK_WORDS: usize = 66;
    let words = blank_words(bytes.len());
    let sparse = || {
        let (blocks, _) = bytes[..BLANKS_MIN].as_chunks::<64>();
        let blanks: u32 = blocks.iter().map(|block| blank_mask(block).count_ones()).sum();
        (blanks as usize) < BLANKS_MIN / 8
    };
    if bytes.len() < BLANKS_MIN || sparse() {
        body(Blanks::default())
    } else if words <= STACK_WORDS {
        let mut storage = [0_u64; STACK_WORDS];
        body(Blanks::build(bytes, &mut storage))
    } else {
        let mut storage = vec![0_u64; words];
        body(Blanks::build(bytes, &mut storage))
    }
}

/// The first slot of the key cache for the key whose bytes are `body`; the other one is
/// `slot ^ 1`.
#[inline]
pub fn key_slot(body: &[u8]) -> usize {
    let len = body.len();
    let (head, tail) = if len >= 8 {
        (load_u64(body, 0), load_u64(body, len - 8))
    } else {
        let word = short_word(body);
        (word, word)
    };
    let mixed =
        (head ^ tail.rotate_left(29) ^ body.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (mixed >> (64 - KEY_SLOTS.trailing_zeros())) as usize
}

/// The little-endian word of `bytes[at..at + 8]`.
#[inline(always)]
fn load_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

/// The little-endian word of `bytes[at..at + 4]`.
#[inline(always)]
fn load_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

/// The bytes of a slice shorter than eight as a little-endian word, zero padded, read
/// with overlapping loads rather than a copy.
#[inline(always)]
fn short_word(bytes: &[u8]) -> u64 {
    let len = bytes.len();
    debug_assert!(len < 8);
    if len >= 4 {
        // The two loads overlap on equal bytes at equal positions.
        u64::from(load_u32(bytes, 0)) | (u64::from(load_u32(bytes, len - 4)) << (8 * (len - 4)))
    } else if len != 0 {
        u64::from(bytes[0]) | (u64::from(bytes[len / 2]) << (8 * (len / 2))) | (u64::from(bytes[len - 1]) << (8 * (len - 1)))
    } else {
        0
    }
}

/// Whether `a` and `b` are equal, with at most two overlapping loads of each for the
/// short keys scanners compare, `memcmp` only past sixteen bytes.
#[inline]
pub fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    let len = a.len();
    if len != b.len() {
        return false;
    }
    if len > 16 {
        a == b
    } else if len >= 8 {
        load_u64(a, 0) == load_u64(b, 0) && load_u64(a, len - 8) == load_u64(b, len - 8)
    } else {
        short_word(a) == short_word(b)
    }
}

/// Unescaped body of a narrow JSON string, excluding its closing quote.
#[inline]
pub fn plain_body(bytes: &[u8], start: usize, strict: bool) -> Option<&[u8]> {
    let rest = bytes.get(start..)?;
    let end = string_stop(rest, strict);
    (rest.get(end) == Some(&b'"')).then(|| &rest[..end])
}

/// Offset of the first quote, backslash or (in strict mode) control, or the byte length.
#[inline]
pub fn string_stop(bytes: &[u8], strict: bool) -> usize {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let zero = |word: u64| word.wrapping_sub(ONES) & !word;
    let (blocks, tail) = bytes.as_chunks::<8>();
    for (i, &block) in blocks.iter().enumerate() {
        let word = u64::from_le_bytes(block);
        let special = zero(word ^ (ONES * u64::from(b'"')))
            | zero(word ^ (ONES * u64::from(b'\\')));
        let control = if strict { word.wrapping_sub(ONES * 0x20) & !word } else { 0 };
        let hit = (special | control) & HIGH;
        // Borrows can only set spurious bits *after* the first matching byte.
        if hit != 0 {
            return i * 8 + (hit.trailing_zeros() / 8) as usize;
        }
    }
    blocks.len() * 8 + tail.iter().position(|&b| {
        matches!(b, b'"' | b'\\') || (strict && b < 0x20)
    }).unwrap_or(tail.len())
}

/// `S_CHAR`: printable ASCII that needs no escape.
#[inline]
pub const fn plain(c: u32) -> bool {
    c >= 0x20 && c <= 0x7e && c != b'\\' as u32 && c != b'"' as u32
}

/// The two-character escape of `c`, if it has one.
#[inline]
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

/// A cached spelling's set: its four entries, tagged with the bits of their binary64.
#[derive(Clone, Copy)]
struct SpellingSet {
    bits: [u64; SPELLING_WAYS],
    lens: [u8; SPELLING_WAYS],
    /// The entry the next miss replaces, round robin.
    victim: u8,
    bytes: [[u8; NUMBER_ROOM]; SPELLING_WAYS],
}

const SPELLING_SETS: usize = 32;
const SPELLING_WAYS: usize = 4;

/// Per-encode cache for a finite number's shortest spelling, for the repeated values of
/// numeric data sets. Its caller supplies the language's formatting rule. Signed zeros
/// occupy distinguishable entries.
///
/// Four-way set associative: a document's distinct values rarely land five to a set,
/// where a direct-mapped table already evicts on two.
pub struct NumberSpellings {
    sets: [std::mem::MaybeUninit<SpellingSet>; SPELLING_SETS],
    /// The sets initialized so far: a small document touches a few.
    ready: u32,
    misses: u8,
    bypass: u16,
}

impl Default for NumberSpellings {
    fn default() -> Self {
        Self {
            sets: [std::mem::MaybeUninit::uninit(); SPELLING_SETS],
            ready: 0,
            misses: 0,
            bypass: 0,
        }
    }
}

impl NumberSpellings {
    /// High-entropy numeric streams cost more to cache than to format directly.
    /// Occasionally retry the cache in case a later part of the document repeats.
    #[inline]
    pub const fn enabled(&mut self) -> bool {
        if self.bypass == 0 {
            true
        } else {
            self.bypass -= 1;
            false
        }
    }

    /// The ASCII spelling of the finite `f`, filling an entry only on a miss. `format`
    /// writes the spelling to the front of its buffer and returns its length.
    #[inline]
    pub fn get(&mut self, f: f64, format: impl FnOnce(f64, &mut [u8; NUMBER_ROOM]) -> usize) -> &[u8] {
        debug_assert!(f.is_finite());
        let bits = f.to_bits();
        let hash = (bits ^ (bits >> 32)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let index = (hash >> (64 - SPELLING_SETS.trailing_zeros())) as usize;
        let bit = 1u32 << index;
        let slot = &mut self.sets[index];
        let set = if self.ready & bit == 0 {
            self.ready |= bit;
            // All-ones bits are a NaN, which never reaches the cache: no entry matches.
            slot.write(SpellingSet {
                bits: [u64::MAX; SPELLING_WAYS],
                lens: [0; SPELLING_WAYS],
                victim: 0,
                bytes: [[0; NUMBER_ROOM]; SPELLING_WAYS],
            })
        } else {
            // SAFETY: the ready bit is set only when slot.write initialized this set.
            unsafe { slot.assume_init_mut() }
        };
        let way = if let Some(way) = set.bits.iter().position(|&tag| tag == bits) {
            self.misses = 0;
            way
        } else {
            let way = usize::from(set.victim);
            set.victim = (set.victim + 1) % SPELLING_WAYS as u8;
            set.lens[way] = format(f, &mut set.bytes[way]) as u8;
            set.bits[way] = bits;
            self.misses += 1;
            if self.misses == 64 {
                self.misses = 0;
                self.bypass = 1024;
            }
            way
        };
        &set.bytes[way][..usize::from(set.lens[way])]
    }
}

/// Shortest ECMAScript spelling of a finite Number.
pub fn js_decimal(f: f64, out: &mut [u8; 64]) -> &str {
    // SAFETY: the buffer has more than NUMBER_ROOM bytes.
    let len = unsafe { write_js_number(f, out.as_mut_ptr()) };
    // SAFETY: the spelling is ASCII.
    unsafe { std::str::from_utf8_unchecked(&out[..len]) }
}

#[cfg(test)]
mod tests {
    use super::{Blanks, NumberSpellings, blank_words, js_decimal, key_slot, same_bytes, short_word};

    /// Every gap of every length at every offset, and the document's end, skip where a byte
    /// scan stops.
    #[test]
    fn blank_maps_skip_where_a_byte_scan_stops() {
        let scan = |text: &[u8], mut index: usize| {
            while index < text.len() && matches!(text[index], b' ' | b'\t' | b'\r' | b'\n') {
                index += 1;
            }
            index
        };
        for len in [1, 63, 64, 65, 127, 128, 129, 200, 300] {
            for gap in [0, 1, 2, 31, 63, 64, 65, 127, 128, 129, 200] {
                for start in (0..len).step_by(7) {
                    let mut text = vec![b'x'; len];
                    for (i, byte) in text.iter_mut().enumerate().skip(start).take(gap) {
                        *byte = b" \t\r\n"[i % 4];
                    }
                    let mut words = vec![u64::MAX; blank_words(len)];
                    let blanks = Blanks::build(&text, &mut words);
                    for index in 0..=len {
                        assert_eq!(blanks.skip(index), scan(&text, index), "{len} {gap} {start} {index}");
                    }
                }
            }
        }
        for byte in 0..=255_u8 {
            let text = [byte; 70];
            let mut words = [0; 3];
            let blanks = Blanks::build(&text, &mut words);
            let expected = if matches!(byte, b' ' | b'\t' | b'\r' | b'\n') { 70 } else { 0 };
            assert_eq!(blanks.skip(0), expected, "{byte:#x}");
        }
    }

    #[test]
    #[expect(clippy::unnecessary_to_owned, reason = "the copies put equal bytes at another address")]
    fn short_key_words_and_comparisons_match_their_bytes() {
        let source = b"abcdefghijklmnopqrstuvwxyz0123456789";
        for len in 0..8 {
            let mut padded = [0; 8];
            padded[..len].copy_from_slice(&source[..len]);
            assert_eq!(short_word(&source[..len]), u64::from_le_bytes(padded));
        }
        for len in 0..=source.len() {
            let key = &source[..len];
            assert!(same_bytes(key, &key.to_vec()));
            assert_eq!(key_slot(key), key_slot(&key.to_vec()));
            for at in 0..len {
                let mut other = key.to_vec();
                other[at] ^= 1;
                assert!(!same_bytes(key, &other), "{len} {at}");
            }
            if len > 0 {
                assert!(!same_bytes(key, &source[..len - 1]));
            }
        }
    }

    #[test]
    fn whitespace_scan_accepts_exactly_the_four_json_bytes_in_every_lane() {
        for pos in 0..34 {
            for byte in 0..=255 {
                let mut text = [b' '; 34];
                text[pos] = byte;
                let expected = if matches!(byte, b' ' | b'\t' | b'\r' | b'\n') { text.len() } else { pos };
                assert_eq!(super::skip_whitespace_run(&text, 0), expected);
            }
        }
    }

    #[test]
    fn string_stop_matches_scalar_at_word_boundaries() {
        for pos in 0..25 {
            for byte in 0..=255 {
                let mut text = [b'z'; 25];
                text[pos] = byte;
                for strict in [false, true] {
                    let stop = matches!(byte, b'"' | b'\\') || (strict && byte < 32);
                    assert_eq!(super::string_stop(&text, strict), if stop { pos } else { 25 });
                }
            }
        }
    }

    #[test]
    fn javascript_decimal_cutoffs_and_ties() {
        for (value, expected) in [
            (1.0, "1"), (1e-7, "1e-7"), (1e-6, "0.000001"),
            (1.25e-6, "0.00000125"), (-1e20, "-100000000000000000000"),
            (1e21, "1e+21"), (f64::from_bits(1), "5e-324"),
            (1_000_000_000_000_000_128.0, "1000000000000000100"),
            (1_000_000_000_000_000.2, "1000000000000000.2"),
            (0.0, "0"), (-0.0, "0"), (123.0, "123"), (-65.61, "-65.61"),
            (1.5e20, "150000000000000000000"), (-1.5e-7, "-1.5e-7"),
            (-1.234_567_890_123_456_7e-6, "-0.0000012345678901234567"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (1e16, "10000000000000000"), (1.5e-5, "0.000015"),
        ] {
            assert_eq!(js_decimal(value, &mut [0; 64]), expected);
        }
    }

    #[test]
    fn spelling_cache_keeps_every_repeated_value() {
        let mut cache = NumberSpellings::default();
        let mut formatted = 0;
        for _ in 0..3 {
            for i in 0..28 {
                let f = -65.613_617 + f64::from(i) * 0.0061;
                let spelling = cache.get(f, |n, dst| {
                    formatted += 1;
                    let text = n.to_string();
                    dst[..text.len()].copy_from_slice(text.as_bytes());
                    text.len()
                });
                assert_eq!(spelling, f.to_string().as_bytes());
            }
        }
        assert!(formatted <= 32, "{formatted} misses");
    }
}
