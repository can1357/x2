//! JSON output under construction, shared by the JavaScript and Python encoders.
//!
//! Encoders append many short pieces (punctuation, property names, number spellings). Each
//! append tests the spare capacity once and copies without a call into `memcpy`, and the
//! finished text becomes a string without a UTF-8 or ASCII scan: [`Text`] records the
//! largest character written and how many characters the bytes hold.

use core::ptr;

use abi::Value;

use crate::string::{self, Str};
use crate::{Gc, PyResult, Rt};

/// The longest number spelling either language writes: `-0.0000012345678901234567` (25
/// bytes) in JavaScript, `-1.2345678901234567e-308` (24) in Python.
pub const NUMBER_ROOM: usize = 32;

/// Copies `src` to `dst` with at most two overlapping loads and stores of one width for
/// the short pieces encoders append, `memcpy` only past 32 bytes.
///
/// # Safety
/// `dst` is valid for `src.len()` byte writes and does not overlap `src`.
#[inline(always)]
unsafe fn copy_bytes(src: &[u8], dst: *mut u8) {
    let len = src.len();
    let from = src.as_ptr();
    // SAFETY: every load lies within `src` and every store within `dst[..len]`.
    unsafe {
        if len > 32 {
            ptr::copy_nonoverlapping(from, dst, len);
        } else if len >= 16 {
            let head = from.cast::<u128>().read_unaligned();
            let tail = from.add(len - 16).cast::<u128>().read_unaligned();
            dst.cast::<u128>().write_unaligned(head);
            dst.add(len - 16).cast::<u128>().write_unaligned(tail);
        } else if len >= 8 {
            let head = from.cast::<u64>().read_unaligned();
            let tail = from.add(len - 8).cast::<u64>().read_unaligned();
            dst.cast::<u64>().write_unaligned(head);
            dst.add(len - 8).cast::<u64>().write_unaligned(tail);
        } else if len >= 4 {
            let head = from.cast::<u32>().read_unaligned();
            let tail = from.add(len - 4).cast::<u32>().read_unaligned();
            dst.cast::<u32>().write_unaligned(head);
            dst.add(len - 4).cast::<u32>().write_unaligned(tail);
        } else if len != 0 {
            *dst = *from;
            *dst.add(len / 2) = *from.add(len / 2);
            *dst.add(len - 1) = *from.add(len - 1);
        }
    }
}

/// Writes the shortest ECMAScript spelling of the finite `f` (`Number::toString(10)`) to
/// `dst` and returns its length, at most [`NUMBER_ROOM`].
///
/// zmij spells the shortest digits positionally for decimal exponents -5 to 15, with a
/// `.0` after whole numbers, and otherwise as `d.ddd` or `d`, then `e`, a sign and one to
/// three exponent digits. ECMAScript writes exponents -6 to 20 positionally, and exponents
/// with the same sign-and-digits form.
///
/// # Safety
/// `dst` is valid for [`NUMBER_ROOM`] byte writes.
#[inline]
pub unsafe fn write_js_number(f: f64, dst: *mut u8) -> usize {
    debug_assert!(f.is_finite());
    if f == 0.0 {
        // Both zeros.
        // SAFETY: the caller provides NUMBER_ROOM bytes.
        unsafe { *dst = b'0' };
        return 1;
    }
    let mut buffer = zmij::Buffer::new();
    let raw = buffer.format_finite(f).as_bytes();
    let len = raw.len();
    let from = len.saturating_sub(5);
    let Some(e) = raw[from..].iter().position(|&c| c == b'e').map(|at| from + at) else {
        let len = if raw.ends_with(b".0") { len - 2 } else { len };
        // SAFETY: zmij's positional spelling of a binary64 is shorter than NUMBER_ROOM.
        unsafe { copy_bytes(&raw[..len], dst) };
        return len;
    };
    let magnitude = raw[e + 2..]
        .iter()
        .fold(0_usize, |n, &digit| n * 10 + usize::from(digit - b'0'));
    let negative_exponent = raw[e + 1] == b'-';
    if magnitude > if negative_exponent { 6 } else { 20 } {
        // SAFETY: as above; the exponent form is already ECMAScript's.
        unsafe { copy_bytes(raw, dst) };
        return len;
    }
    let sign = usize::from(raw[0] == b'-');
    let lead = raw[sign];
    // The digits after the first, past its point when there are any.
    let rest = raw.get(sign + 2..e).unwrap_or(&[]);
    let mut at = 0;
    // SAFETY: the longest result, a sign, `0.`, five zeros and seventeen digits, is 25
    // bytes; a positive exponent writes at most a sign and 21 digits.
    unsafe {
        let mut put = |bytes: &[u8]| {
            copy_bytes(bytes, dst.add(at));
            at += bytes.len();
        };
        if sign == 1 {
            put(b"-");
        }
        if negative_exponent {
            put(&b"0.00000"[..=magnitude]);
            put(&[lead]);
            put(rest);
        } else if rest.len() <= magnitude {
            put(&[lead]);
            put(rest);
            put(&b"00000000000000000000"[..magnitude - rest.len()]);
        } else {
            put(&[lead]);
            put(&rest[..magnitude]);
            put(b".");
            put(&rest[magnitude..]);
        }
    }
    at
}

const DIGIT_PAIRS: &[u8; 200] = b"0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

/// The decimal spelling of `n`, written to the end of `buffer`.
pub fn format_i64(n: i64, buffer: &mut [u8; 20]) -> &[u8] {
    let mut at = buffer.len();
    let mut magnitude = n.unsigned_abs();
    // Two byte stores per pair: a two-byte `copy_from_slice` is a `memcpy` call.
    let mut pair = |at: usize, pair: usize| {
        buffer[at] = DIGIT_PAIRS[2 * pair];
        buffer[at + 1] = DIGIT_PAIRS[2 * pair + 1];
    };
    while magnitude >= 100 {
        at -= 2;
        pair(at, (magnitude % 100) as usize);
        magnitude /= 100;
    }
    if magnitude >= 10 {
        at -= 2;
        pair(at, magnitude as usize);
    } else {
        at -= 1;
        buffer[at] = b'0' + magnitude as u8;
    }
    if n < 0 {
        at -= 1;
        buffer[at] = b'-';
    }
    &buffer[at..]
}

/// JSON text under construction: UTF-8 bytes, their largest character and their count.
#[derive(Clone, Default)]
pub struct Text {
    bytes: Vec<u8>,
    /// The largest character written, or [`UNKNOWN_TOP`] once a truncation removed text
    /// outside ASCII.
    top: u32,
    /// The bytes that continue a character: the byte length less the character count.
    continuations: usize,
}

/// [`Text::top`] when it is no longer known.
const UNKNOWN_TOP: u32 = u32::MAX;

/// A stored code unit of a string ([`Text::quote_units`]): `u8`, `u16` or `u32`.
pub trait CodeUnit: Copy + Into<u32> {
    /// The units in a `u64`.
    const LANES: usize;
    /// One in the lowest bit of each lane of a word of units.
    const ONES: u64;
    /// The top bit of each lane.
    const SIGNS: u64 = Self::ONES << (64 / Self::LANES - 1);
    /// The bits of each lane from 0x80 up.
    const WIDE: u64 = Self::ONES * ((u64::MAX >> (64 - 64 / Self::LANES)) & !0x7F);

    /// The first [`Self::LANES`] of `units` (at least that many), the first in the low lane.
    fn word(units: &[Self]) -> u64;

    /// Writes the leading units of `units` that a JSON string literal holds unchanged
    /// ([`crate::json::plain`]) to `out` as bytes and returns how many.
    ///
    /// # Safety
    /// `out` is valid for `units.len()` byte writes.
    unsafe fn copy_plain_prefix(units: &[Self], out: *mut u8) -> usize;
}

impl CodeUnit for u8 {
    const LANES: usize = 8;
    const ONES: u64 = 0x0101_0101_0101_0101;

    #[inline(always)]
    fn word(units: &[Self]) -> u64 {
        u64::from_le_bytes(*units.first_chunk().expect("a word of units"))
    }

    #[inline(always)]
    unsafe fn copy_plain_prefix(units: &[Self], out: *mut u8) -> usize {
        let run = &units[..plain_prefix(units)];
        // SAFETY: caller contract; `run` is a prefix of `units`.
        unsafe { copy_bytes(run, out) };
        run.len()
    }
}

impl CodeUnit for u16 {
    const LANES: usize = 4;
    const ONES: u64 = 0x0001_0001_0001_0001;

    #[inline(always)]
    fn word(units: &[Self]) -> u64 {
        let &[a, b, c, d] = units.first_chunk().expect("a word of units");
        u64::from(a) | (u64::from(b) << 16) | (u64::from(c) << 32) | (u64::from(d) << 48)
    }

    #[inline(always)]
    unsafe fn copy_plain_prefix(units: &[Self], out: *mut u8) -> usize {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        let start = {
            let mut index = 0;
            while let Some(block) = units.get(index..).and_then(<[u16]>::first_chunk::<8>) {
                // SAFETY: eight of the caller's `units.len()` writable bytes from `index`.
                let special = unsafe { narrow_block(block, out.add(index)) };
                if special != 0 {
                    return index + (special.trailing_zeros() / NARROW_MASK_BITS) as usize;
                }
                index += 8;
            }
            index
        };
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let start = 0;
        let narrow = |word: u64, at: *mut u8| {
            // Lanes a, b, c, d at bits 0, 16, 32, 48 (each below 0x80): pair them into
            // `a | b << 8` and `c | d << 8` at bits 0 and 32, then join the pairs.
            let pairs = (word | (word >> 8)) & 0x0000_FFFF_0000_FFFF;
            let bytes = (pairs | (pairs >> 16)) as u32;
            // SAFETY: `narrow_plain_words` passes room for a word's four units.
            unsafe { at.cast::<[u8; 4]>().write_unaligned(bytes.to_le_bytes()) };
        };
        // SAFETY: caller contract, the units before `start` written above.
        unsafe { narrow_plain_words(units, out, start, narrow) }
    }
}

/// Mask bits [`narrow_block`] reports per unit.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const NARROW_MASK_BITS: u32 = if cfg!(target_arch = "x86_64") { 2 } else { 8 };

/// Writes the eight units of `block` truncated to bytes at `out` (the bytes of the units
/// [`crate::json::plain`] accepts are those units) and returns bits
/// `NARROW_MASK_BITS * i ..` set where unit `i` is not plain.
///
/// # Safety
/// `out` is valid for eight byte writes.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn narrow_block(block: &[u16; 8], out: *mut u8) -> u32 {
    use core::arch::x86_64::{
        _mm_cmpeq_epi16, _mm_cmpgt_epi16, _mm_cmplt_epi16, _mm_loadu_si128, _mm_movemask_epi8,
        _mm_or_si128, _mm_packus_epi16, _mm_set1_epi16, _mm_storel_epi64,
    };
    // SAFETY: SSE2 is part of every x86-64 target; `block` is sixteen readable bytes and
    // `out` eight writable ones (caller contract).
    unsafe {
        let units = _mm_loadu_si128(block.as_ptr().cast());
        let equals = |unit: u8| _mm_cmpeq_epi16(units, _mm_set1_epi16(i16::from(unit)));
        // Signed compares: a unit from 0x8000 up is negative, so below 0x20.
        let special = _mm_or_si128(
            _mm_or_si128(_mm_cmplt_epi16(units, _mm_set1_epi16(0x20)), _mm_cmpgt_epi16(units, _mm_set1_epi16(0x7e))),
            _mm_or_si128(equals(b'"'), equals(b'\\')),
        );
        _mm_storel_epi64(out.cast(), _mm_packus_epi16(units, units));
        _mm_movemask_epi8(special).cast_unsigned()
    }
}

/// As the x86-64 [`narrow_block`], eight mask bits per unit.
///
/// # Safety
/// `out` is valid for eight byte writes.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn narrow_block(block: &[u16; 8], out: *mut u8) -> u64 {
    use core::arch::aarch64::{
        vceqq_u16, vcgtq_u16, vcltq_u16, vdupq_n_u16, vget_lane_u64, vld1q_u16, vmovn_u16,
        vorrq_u16, vreinterpret_u64_u8, vst1_u8,
    };
    // SAFETY: NEON is part of every AArch64 target; `block` is sixteen readable bytes and
    // `out` eight writable ones (caller contract).
    unsafe {
        let units = vld1q_u16(block.as_ptr());
        let equals = |unit: u8| vceqq_u16(units, vdupq_n_u16(u16::from(unit)));
        let special = vorrq_u16(
            vorrq_u16(vcltq_u16(units, vdupq_n_u16(0x20)), vcgtq_u16(units, vdupq_n_u16(0x7e))),
            vorrq_u16(equals(b'"'), equals(b'\\')),
        );
        vst1_u8(out, vmovn_u16(units));
        vget_lane_u64::<0>(vreinterpret_u64_u8(vmovn_u16(special)))
    }
}

impl CodeUnit for u32 {
    const LANES: usize = 2;
    const ONES: u64 = 0x0000_0001_0000_0001;

    #[inline(always)]
    fn word(units: &[Self]) -> u64 {
        let &[a, b] = units.first_chunk().expect("a word of units");
        u64::from(a) | (u64::from(b) << 32)
    }

    #[inline(always)]
    unsafe fn copy_plain_prefix(units: &[Self], out: *mut u8) -> usize {
        let narrow = |word: u64, at: *mut u8| {
            let bytes = (word | (word >> 24)) as u16;
            // SAFETY: `narrow_plain_words` passes room for a word's two units.
            unsafe { at.cast::<[u8; 2]>().write_unaligned(bytes.to_le_bytes()) };
        };
        // SAFETY: caller contract.
        unsafe { narrow_plain_words(units, out, 0, narrow) }
    }
}

/// The number of leading `units` that a JSON string literal holds unchanged
/// ([`crate::json::plain`]), tested a word of units at a time.
#[inline(always)]
fn plain_prefix<U: CodeUnit>(units: &[U]) -> usize {
    let mut index = 0;
    while index + U::LANES <= units.len() {
        let hit = special_lanes::<U>(U::word(&units[index..]));
        if hit != 0 {
            return index + hit.trailing_zeros() as usize / (64 / U::LANES);
        }
        index += U::LANES;
    }
    index + units[index..].iter().take_while(|&&unit| crate::json::plain(unit.into())).count()
}

/// The sign bit of each lane of `word` whose unit is not [`crate::json::plain`], and maybe
/// spurious bits in lanes after the first such: only the lowest set bit is exact.
#[inline(always)]
fn special_lanes<U: CodeUnit>(word: u64) -> u64 {
    // Borrows only set spurious bits in lanes after the first that matches.
    let zero = |word: u64| word.wrapping_sub(U::ONES) & !word & U::SIGNS;
    let control = word.wrapping_sub(U::ONES * 0x20) & !word & U::SIGNS;
    let special = zero(word ^ (U::ONES * u64::from(b'"')))
        | zero(word ^ (U::ONES * u64::from(b'\\')))
        | zero(word ^ (U::ONES * 0x7F));
    (word & U::WIDE) | control | special
}

/// [`CodeUnit::copy_plain_prefix`] of wide units, a word of units per test, from `index`
/// (the units before it already written); `narrow` writes a plain word's lanes as bytes.
///
/// # Safety
/// `out` is valid for `units.len()` byte writes.
#[inline(always)]
unsafe fn narrow_plain_words<U: CodeUnit>(
    units: &[U], out: *mut u8, mut index: usize, narrow: impl Fn(u64, *mut u8),
) -> usize {
    while index + U::LANES <= units.len() {
        let word = U::word(&units[index..]);
        let hit = special_lanes::<U>(word);
        if hit != 0 {
            let plain = hit.trailing_zeros() as usize / (64 / U::LANES);
            for offset in 0..plain {
                // SAFETY: within the first `units.len()` bytes of `out`.
                unsafe { out.add(index + offset).write(units[index + offset].into() as u8) };
            }
            return index + plain;
        }
        // SAFETY: as above, `U::LANES` bytes from `index`.
        narrow(word, unsafe { out.add(index) });
        index += U::LANES;
    }
    while let Some(&unit) = units.get(index)
        && crate::json::plain(unit.into())
    {
        // SAFETY: as above.
        unsafe { out.add(index).write(unit.into() as u8) };
        index += 1;
    }
    index
}

impl Text {
    /// Empty text with room for `capacity` bytes.
    pub fn with_capacity(capacity: usize) -> Self {
        Self { bytes: Vec::with_capacity(capacity), top: 0, continuations: 0 }
    }

    /// The length in bytes.
    pub const fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Whether nothing has been written.
    pub const fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Whether every byte is ASCII.
    pub const fn is_ascii(&self) -> bool {
        self.top < 0x80
    }

    /// The text written so far.
    pub fn as_str(&self) -> &str {
        // SAFETY: every append writes ASCII or a whole `str`/`char`, and `truncate` keeps
        // character boundaries.
        unsafe { core::str::from_utf8_unchecked(&self.bytes) }
    }

    /// Shortens the text to `len` bytes, a length it had before.
    pub fn truncate(&mut self, len: usize) {
        assert!(self.as_str().is_char_boundary(len));
        let removed = &self.bytes[len..];
        if !removed.is_ascii() {
            self.continuations -= removed.iter().filter(|&&byte| byte & 0xC0 == 0x80).count();
            self.top = UNKNOWN_TOP;
        }
        self.bytes.truncate(len);
    }

    /// Removes everything.
    pub fn clear(&mut self) {
        self.bytes.clear();
        self.top = 0;
        self.continuations = 0;
    }

    /// Ensures room for `extra` more bytes.
    #[inline(always)]
    pub fn reserve(&mut self, extra: usize) {
        if self.bytes.capacity() - self.bytes.len() < extra {
            self.grow(extra);
        }
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, extra: usize) {
        // Doubling, from a size worth starting a document with.
        self.bytes.reserve(extra.max(self.bytes.capacity()).max(256));
    }

    /// Appends one ASCII byte.
    #[inline(always)]
    pub fn byte(&mut self, byte: u8) {
        debug_assert!(byte.is_ascii());
        self.reserve(1);
        let len = self.bytes.len();
        // SAFETY: `reserve` made room for one more byte.
        unsafe {
            self.bytes.as_mut_ptr().add(len).write(byte);
            self.bytes.set_len(len + 1);
        }
    }

    /// Appends ASCII bytes.
    #[inline(always)]
    pub fn ascii(&mut self, bytes: &[u8]) {
        debug_assert!(bytes.is_ascii());
        self.raw(bytes);
    }

    /// Appends ASCII bytes into room an earlier [`Self::reserve`] made.
    ///
    /// # Safety
    /// The spare capacity holds at least `bytes.len()` bytes.
    #[inline(always)]
    pub unsafe fn ascii_reserved(&mut self, bytes: &[u8]) {
        debug_assert!(bytes.is_ascii() && self.bytes.capacity() - self.bytes.len() >= bytes.len());
        let len = self.bytes.len();
        // SAFETY: the caller made room; the spare capacity cannot overlap `bytes`.
        unsafe {
            copy_bytes(bytes, self.bytes.as_mut_ptr().add(len));
            self.bytes.set_len(len + bytes.len());
        }
    }

    #[inline(always)]
    fn raw(&mut self, bytes: &[u8]) {
        self.reserve(bytes.len());
        let len = self.bytes.len();
        // SAFETY: `reserve` made room, and the spare capacity cannot overlap `bytes`.
        unsafe {
            copy_bytes(bytes, self.bytes.as_mut_ptr().add(len));
            self.bytes.set_len(len + bytes.len());
        }
    }

    /// Appends text.
    #[inline]
    pub fn push_str(&mut self, text: &str) {
        if !text.is_ascii() {
            for c in text.chars() {
                self.top = self.top.max(u32::from(c));
                self.continuations += c.len_utf8() - 1;
            }
        }
        self.raw(text.as_bytes());
    }

    /// Appends one character.
    #[inline]
    pub fn push_char(&mut self, c: char) {
        if c.is_ascii() {
            self.byte(c as u8);
        } else {
            self.top = self.top.max(u32::from(c));
            self.continuations += c.len_utf8() - 1;
            self.raw(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }

    /// Appends all of `other`.
    pub fn append(&mut self, other: &Self) {
        self.top = self.top.max(other.top);
        self.continuations += other.continuations;
        self.raw(&other.bytes);
    }

    /// Appends the stored code points `units` of a string as the body of an ECMA-262
    /// `QuoteJSONString` (without the quotes): the short escapes, `\u00XX` for other
    /// controls, `\uXXXX` for a lone surrogate, and every other character as itself. Two
    /// stored surrogate halves in a row are one character.
    pub fn quote_units<U: CodeUnit>(&mut self, units: &[U]) {
        /// Units encoded per capacity check: each writes at most six bytes (`\uXXXX`).
        const CHUNK: usize = 128;
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let (mut index, mut top, mut continuations) = (0, self.top, self.continuations);
        while index < units.len() {
            let end = (index + CHUNK).min(units.len());
            self.reserve((end - index) * 6);
            let len = self.bytes.len();
            let mut written = 0;
            // SAFETY: `reserve` made room for six bytes per unit before `end`; a unit writes
            // at most six, a stored pair (two units, possibly ending past `end`) four.
            unsafe {
                let out = self.bytes.as_mut_ptr().add(len);
                while index < end {
                    // Runs of special units, such as box drawing, skip the word scan.
                    if crate::json::plain(units[index].into()) {
                        let run = U::copy_plain_prefix(&units[index..end], out.add(written));
                        index += run;
                        written += run;
                        if index == end {
                            break;
                        }
                    }
                    let mut c = units[index].into();
                    index += 1;
                    if c < 0x80 {
                        if let Some(escape) = crate::json::short_escape(c) {
                            out.add(written).cast::<[u8; 2]>().write_unaligned([b'\\', escape]);
                            written += 2;
                        } else if c < 0x20 {
                            let digit = |shift: u32| HEX[((c >> shift) & 15) as usize];
                            out.add(written).cast::<[u8; 6]>().write_unaligned([b'\\', b'u', b'0', b'0', digit(4), digit(0)]);
                            written += 6;
                        } else {
                            // DEL needs no escape.
                            out.add(written).write(c as u8);
                            written += 1;
                        }
                        continue;
                    }
                    if c.wrapping_sub(0xD800) < 0x800 {
                        let low = units.get(index).map_or(0, |&low| low.into());
                        if c < 0xDC00 && (0xDC00..0xE000).contains(&low) {
                            c = 0x1_0000 + ((c - 0xD800) << 10) + (low - 0xDC00);
                            index += 1;
                        } else {
                            let digit = |shift: u32| HEX[((c >> shift) & 15) as usize];
                            out.add(written).cast::<[u8; 6]>().write_unaligned([b'\\', b'u', b'd', digit(8), digit(4), digit(0)]);
                            written += 6;
                            continue;
                        }
                    }
                    let size = string::put_scalar(c, out.add(written));
                    written += size;
                    continuations += size - 1;
                    top = top.max(c);
                }
                self.bytes.set_len(len + written);
            }
        }
        self.top = top;
        self.continuations = continuations;
    }

    /// Appends the decimal spelling of `n`.
    #[inline(always)]
    pub fn int(&mut self, n: i64) {
        if (0..10).contains(&n) {
            self.byte(b'0' + n as u8);
        } else {
            self.long_int(n);
        }
    }

    #[inline(never)]
    fn long_int(&mut self, n: i64) {
        self.ascii(format_i64(n, &mut [0; 20]));
    }

    /// Appends `Number::toString(10)` of the finite `f`, formatted in place.
    #[inline]
    pub fn js_number(&mut self, f: f64) {
        self.reserve(NUMBER_ROOM);
        let len = self.bytes.len();
        // SAFETY: `reserve` made room for NUMBER_ROOM bytes, all of them ASCII once written.
        unsafe {
            let written = write_js_number(f, self.bytes.as_mut_ptr().add(len));
            self.bytes.set_len(len + written);
        }
    }

    /// Appends `"text"` when `text` needs no escape at all ([`string::json_plain`]), which
    /// is remembered per string; `false`, writing nothing, otherwise.
    #[inline]
    pub fn plain_string(&mut self, text: Gc<Str>) -> bool {
        if !string::json_plain(text) {
            return false;
        }
        let units = string::narrow_units(&text).expect("ASCII storage");
        self.reserve(units.len() + 2);
        let len = self.bytes.len();
        // SAFETY: `reserve` made room for the quotes and the units, all ASCII.
        unsafe {
            let at = self.bytes.as_mut_ptr().add(len);
            at.write(b'"');
            copy_bytes(units, at.add(1));
            at.add(units.len() + 1).write(b'"');
            self.bytes.set_len(len + units.len() + 2);
        }
        true
    }

    /// The finished text as a string, copied once, scanned only if a truncation removed
    /// text outside ASCII.
    ///
    /// # Errors
    /// Allocation failure.
    pub fn finish(&self, rt: &mut Rt) -> PyResult<Value> {
        match self.top {
            // SAFETY: nothing outside ASCII was written.
            0..0x80 => unsafe { string::from_ascii_unchecked(rt, &self.bytes) },
            UNKNOWN_TOP => string::from_str(rt, self.as_str()),
            // SAFETY: every append counted its characters and raised `top` to its largest.
            top => unsafe { string::from_str_extent(rt, self.as_str(), self.bytes.len() - self.continuations, top) },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CodeUnit, Text, format_i64, plain_prefix};

    /// [`plain_prefix`] stops at the first unit that is not plain, wherever it falls in a
    /// word and whatever follows it.
    fn plain_prefix_matches<U: CodeUnit + TryFrom<u32>>() {
        let specials = [0, 0x1F, 0x22, 0x5C, 0x7F, 0x80, 0xFF, 0x100, 0x2500, 0xD800, 0xFFFF, 0x1_0000, 0x10_FFFF];
        for &special in &specials {
            let Ok(special) = U::try_from(special) else { continue };
            for len in 0..20 {
                for at in 0..=len {
                    let mut units: Vec<U> = (0..len).filter_map(|i| U::try_from(0x20 + (i as u32 % 2) * 0x5D).ok()).collect();
                    if at < len {
                        units[at] = special;
                        // A later unit that borrows must not move the answer.
                        if at + 1 < len {
                            units[at + 1] = U::try_from(0).ok().expect("zero unit");
                        }
                    }
                    let expected = units.iter().take_while(|&&unit| crate::json::plain(unit.into())).count();
                    assert_eq!(plain_prefix(&units), expected, "len {len} at {at}");
                }
            }
        }
    }

    #[test]
    fn plain_prefix_in_every_width() {
        plain_prefix_matches::<u8>();
        plain_prefix_matches::<u16>();
        plain_prefix_matches::<u32>();
    }

    #[test]
    fn integers_and_short_copies() {
        for n in [0, 7, -7, 10, 99, 100, -101, 123_456_789, i64::MAX, i64::MIN] {
            assert_eq!(format_i64(n, &mut [0; 20]), n.to_string().as_bytes());
        }
        let source = "0123456789abcdefghijklmnopqrstuvwxyz0123456789";
        for len in 0..=source.len() {
            let mut text = Text::default();
            text.byte(b'<');
            text.push_str(&source[..len]);
            assert_eq!(text.as_str(), format!("<{}", &source[..len]));
        }
        let mut text = Text::default();
        text.push_char('é');
        assert!(!text.is_ascii());
        text.clear();
        text.js_number(-1e21);
        assert!(text.is_ascii());
        assert_eq!(text.as_str(), "-1e+21");
    }
}
