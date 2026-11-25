//! JSON output under construction, shared by the JavaScript and Python encoders.
//!
//! Encoders append many short pieces (punctuation, property names, number spellings). Each
//! append tests the spare capacity once and copies without a call into `memcpy`, and the
//! finished text becomes a string without a UTF-8 or ASCII scan: [`Text`] records whether
//! anything outside ASCII was written.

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
            put(&b"0.00000"[..magnitude + 1]);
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
    while magnitude >= 100 {
        let pair = (magnitude % 100) as usize * 2;
        magnitude /= 100;
        at -= 2;
        buffer[at..at + 2].copy_from_slice(&DIGIT_PAIRS[pair..pair + 2]);
    }
    if magnitude >= 10 {
        let pair = magnitude as usize * 2;
        at -= 2;
        buffer[at..at + 2].copy_from_slice(&DIGIT_PAIRS[pair..pair + 2]);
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

/// JSON text under construction: UTF-8 bytes, and whether any of them is outside ASCII.
#[derive(Clone, Default)]
pub struct Text {
    bytes: Vec<u8>,
    non_ascii: bool,
}

impl Text {
    /// Empty text with room for `capacity` bytes.
    pub fn with_capacity(capacity: usize) -> Self {
        Self { bytes: Vec::with_capacity(capacity), non_ascii: false }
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
        !self.non_ascii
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
        self.bytes.truncate(len);
    }

    /// Removes everything.
    pub fn clear(&mut self) {
        self.bytes.clear();
        self.non_ascii = false;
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
        self.non_ascii |= !text.is_ascii();
        self.raw(text.as_bytes());
    }

    /// Appends one character.
    #[inline]
    pub fn push_char(&mut self, c: char) {
        if c.is_ascii() {
            self.byte(c as u8);
        } else {
            self.non_ascii = true;
            self.raw(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }

    /// Appends all of `other`.
    pub fn append(&mut self, other: &Self) {
        self.non_ascii |= other.non_ascii;
        self.raw(&other.bytes);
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

    /// The finished text as a string, copied once and scanned only if it is not ASCII.
    ///
    /// # Errors
    /// Allocation failure.
    pub fn finish(&self, rt: &mut Rt) -> PyResult<Value> {
        if self.non_ascii {
            string::from_str(rt, self.as_str())
        } else {
            // SAFETY: nothing outside ASCII was written.
            unsafe { string::from_ascii_unchecked(rt, &self.bytes) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Text, format_i64};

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
