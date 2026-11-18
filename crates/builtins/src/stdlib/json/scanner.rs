//! `_json.Scanner` (`make_scanner`) and `scanstring`: `CPython`'s recursive-descent JSON
//! decoder over the code points of one string.
//!
//! The decoder is written once over [`Units`] and compiled twice: for one-byte strings
//! ([`Narrow`], a byte slice: whitespace skipped sixteen bytes at a time, repeated keys
//! answered from the scanner's key cache) and for wider ones ([`Wide`]). Numbers are read in
//! one pass ([`number`]).

use std::borrow::Cow;
use std::cell::Cell;
use std::ops::Range;

use abi::Value;
use objects::descr::{self, MemberAccess};
use objects::native::{self, NativeObject};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, attribute, attrs,
    dict, int, intern, list, mro, number as numbers, slots, string, tuple,
};
use vm::VmThread;

use super::number;
use super::{Bound, decode_error, decode_error_instance, missing, not_a_string, stop_iteration};

const STRICT: usize = 0;
const OBJECT_HOOK: usize = 1;
const OBJECT_PAIRS_HOOK: usize = 2;
const ARRAY_HOOK: usize = 3;
const PARSE_FLOAT: usize = 4;
const PARSE_INT: usize = 5;
const PARSE_CONSTANT: usize = 6;
/// The context attributes, in `CPython`'s lookup order and field order.
const ATTRIBUTES: [&str; 7] = [
    "strict",
    "object_hook",
    "object_pairs_hook",
    "array_hook",
    "parse_float",
    "parse_int",
    "parse_constant",
];
/// The field of the key cache: a list of [`KEY_SLOTS`] strings or `None`s, made by the
/// scanner's first call.
const KEYS: usize = 7;
/// The field of the scratch list the last call left for the next: `None` during a call, and
/// after one that grew the list past [`STACK_KEPT`] items.
const STACK: usize = 8;
/// Instance fields: [`ATTRIBUTES`], [`KEYS`] and [`STACK`].
const FIELDS: usize = 9;

/// Entries of a scanner's key cache: half as many pairs, a key being in either slot of its
/// pair.
const KEY_SLOTS: usize = 64;

/// The longest key, in bytes, the key cache holds: the cache lives as long as its scanner.
const KEY_CACHED: usize = 64;

/// The largest capacity of a scratch list that is kept for the scanner's next call.
const STACK_KEPT: usize = 1024;

/// Identifies `_json.Scanner` instances; the configuration lives in the instance fields.
struct ScannerObject;

// SAFETY: a unit payload: no GC references, owned resources or destructor.
unsafe impl NativeObject for ScannerObject {}

const fn is_whitespace(c: u32) -> bool {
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
fn skip_whitespace_run(bytes: &[u8], mut index: usize) -> usize {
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
fn skip_whitespace_run(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() && is_whitespace(u32::from(bytes[index])) {
        index += 1;
    }
    index
}

const fn hex_value(c: u32) -> Option<u32> {
    match c {
        0x30..=0x39 => Some(c - 0x30),
        0x61..=0x66 => Some(c - 0x61 + 10),
        0x41..=0x46 => Some(c - 0x41 + 10),
        _ => None,
    }
}

/// The code points of the string being decoded, borrowed for `'a`. Python string indices
/// address code points (never UTF-8 offsets), so a one-byte string is its byte slice.
trait Units<'a>: Copy {
    /// The number of code points.
    fn len(self) -> usize;

    /// The code point at `index`; `None` at the end and past it.
    fn get(self, index: usize) -> Option<u32>;

    /// The index of the first code point at or after `index` that is not JSON whitespace.
    fn skip_whitespace(self, index: usize) -> usize;

    /// Do the code points from `index` on start with the ASCII `word`?
    fn starts_with(self, index: usize, word: &[u8]) -> bool;

    /// Appends the code points of `range` to `out`.
    fn extend(self, range: Range<usize>, out: &mut Vec<u32>);

    /// ASCII bytes that start with the number token at `start` (`start < len()`) if one
    /// starts there: at least every character a number can hold, from `start` on.
    fn number_text(self, start: usize) -> Cow<'a, [u8]>;

    /// The bytes of the string body at `start` when it needs no decoding: closed by a quote
    /// before any backslash and, with `strict`, any control character.
    fn plain_body(self, start: usize, strict: bool) -> Option<&'a [u8]>;
}

/// A one-byte string's code points (ASCII or Latin-1).
#[derive(Clone, Copy)]
struct Narrow<'a>(&'a [u8]);

impl<'a> Units<'a> for Narrow<'a> {
    #[inline(always)]
    fn len(self) -> usize {
        self.0.len()
    }

    #[inline(always)]
    fn get(self, index: usize) -> Option<u32> {
        self.0.get(index).map(|&byte| u32::from(byte))
    }

    #[inline(always)]
    fn skip_whitespace(self, index: usize) -> usize {
        match self.0.get(index) {
            Some(&byte) if is_whitespace(u32::from(byte)) => skip_whitespace_run(self.0, index + 1),
            _ => index,
        }
    }

    #[inline(always)]
    fn starts_with(self, index: usize, word: &[u8]) -> bool {
        self.0
            .get(index..)
            .is_some_and(|rest| rest.starts_with(word))
    }

    fn extend(self, range: Range<usize>, out: &mut Vec<u32>) {
        out.extend(self.0[range].iter().copied().map(u32::from));
    }

    #[inline(always)]
    fn number_text(self, start: usize) -> Cow<'a, [u8]> {
        Cow::Borrowed(&self.0[start..])
    }

    #[inline(always)]
    fn plain_body(self, start: usize, strict: bool) -> Option<&'a [u8]> {
        let rest = self.0.get(start..)?;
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
}

/// The code points of a string wider than one byte per code point.
#[derive(Clone, Copy)]
struct Wide(Gc<string::Str>);

impl<'a> Units<'a> for Wide {
    fn len(self) -> usize {
        string::len(self.0)
    }

    fn get(self, index: usize) -> Option<u32> {
        (index < string::len(self.0)).then(|| string::code_point_at(self.0, index))
    }

    fn skip_whitespace(self, mut index: usize) -> usize {
        while self.get(index).is_some_and(is_whitespace) {
            index += 1;
        }
        index
    }

    fn starts_with(self, index: usize, word: &[u8]) -> bool {
        word.iter()
            .enumerate()
            .all(|(offset, &byte)| self.get(index + offset) == Some(u32::from(byte)))
    }

    fn extend(self, range: Range<usize>, out: &mut Vec<u32>) {
        out.extend(range.map(|index| string::code_point_at(self.0, index)));
    }

    fn number_text(self, start: usize) -> Cow<'a, [u8]> {
        let character = |index: usize| {
            self.get(index)
                .and_then(|c| u8::try_from(c).ok())
                .filter(|byte| matches!(byte, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'))
        };
        Cow::Owned((start..).map_while(character).collect())
    }

    fn plain_body(self, _start: usize, _strict: bool) -> Option<&'a [u8]> {
        None
    }
}

/// `scanstring_unicode` over `units`, the code points of the string `text`: decodes the JSON
/// string whose body starts at `end` (just after the opening quote) and returns it with the
/// index after the closing quote.
fn scan_string<'a, U: Units<'a>>(
    rt: &mut Rt,
    units: U,
    object: Gc<string::Str>,
    text: Value,
    end: isize,
    strict: bool,
) -> PyResult<(Value, usize)> {
    let len = units.len();
    if end < 0 || end as usize > len {
        return Err(rt.raise(Exc::ValueError, "end is out of bounds"));
    }
    let begin = end - 1;
    let mut end = end as usize;
    let mut chunks: Vec<u32> = Vec::new();
    let mut written = false;
    loop {
        // Find the end of the string or the next escape.
        let mut c = 0;
        let mut next = end;
        while let Some(point) = units.get(next) {
            c = point;
            if c == u32::from(b'"') || c == u32::from(b'\\') {
                break;
            }
            if c <= 0x1f && strict {
                return Err(decode_error(
                    rt,
                    "Invalid control character at",
                    text,
                    next as isize,
                ));
            }
            next += 1;
        }
        if c == u32::from(b'"') {
            if !written {
                let value = string::substring(rt, object, end, next)?;
                return Ok((value, next + 1));
            }
        } else if c != u32::from(b'\\') {
            return Err(decode_error(
                rt,
                "Unterminated string starting at",
                text,
                begin,
            ));
        }
        units.extend(end..next, &mut chunks);
        written = true;
        next += 1;
        if c == u32::from(b'"') {
            end = next;
            break;
        }
        let Some(escape) = units.get(next) else {
            return Err(decode_error(
                rt,
                "Unterminated string starting at",
                text,
                begin,
            ));
        };
        c = escape;
        if c == u32::from(b'u') {
            next += 1;
            end = next + 4;
            if end > len {
                return Err(decode_error(
                    rt,
                    "Invalid \\uXXXX escape",
                    text,
                    next as isize - 1,
                ));
            }
            c = 0;
            for i in next..end {
                let Some(value) = units.get(i).and_then(hex_value) else {
                    return Err(decode_error(
                        rt,
                        "Invalid \\uXXXX escape",
                        text,
                        end as isize - 5,
                    ));
                };
                c = (c << 4) | value;
            }
            next = end;
            // A high surrogate followed by an escaped low surrogate is one code point.
            if (0xd800..=0xdbff).contains(&c)
                && end + 6 < len
                && units.get(next) == Some(u32::from(b'\\'))
                && units.get(next + 1) == Some(u32::from(b'u'))
            {
                end += 6;
                let mut low = 0;
                for i in next + 2..end {
                    let Some(value) = units.get(i).and_then(hex_value) else {
                        return Err(decode_error(
                            rt,
                            "Invalid \\uXXXX escape",
                            text,
                            end as isize - 5,
                        ));
                    };
                    low = (low << 4) | value;
                }
                if (0xdc00..=0xdfff).contains(&low) {
                    c = 0x1_0000 + (((c - 0xd800) << 10) | (low - 0xdc00));
                } else {
                    end -= 6;
                }
            }
        } else {
            end = next + 1;
            c = match u8::try_from(c) {
                Ok(b'"') => 0x22,
                Ok(b'\\') => 0x5c,
                Ok(b'/') => 0x2f,
                Ok(b'b') => 0x08,
                Ok(b'f') => 0x0c,
                Ok(b'n') => 0x0a,
                Ok(b'r') => 0x0d,
                Ok(b't') => 0x09,
                _ => {
                    return Err(decode_error(rt, "Invalid \\escape", text, end as isize - 2));
                }
            };
        }
        chunks.push(c);
    }
    let value = string::from_code_points(rt, &chunks)?;
    Ok((value, end))
}

/// `_json.scanstring`'s body: [`scan_string`] over the string `text` (`object`).
pub(super) fn scanstring(
    rt: &mut Rt,
    object: Gc<string::Str>,
    text: Value,
    end: isize,
    strict: bool,
) -> PyResult<(Value, usize)> {
    match string::narrow_units(&object) {
        Some(bytes) => scan_string(rt, Narrow(bytes), object, text, end, strict),
        None => scan_string(rt, Wide(object), object, text, end, strict),
    }
}

/// One scanner's configuration, read from its instance fields, and the lists of one call.
#[derive(Clone, Copy)]
struct Config {
    strict: bool,
    object_hook: Value,
    object_pairs_hook: Value,
    array_hook: Value,
    parse_float: Option<Value>,
    parse_int: Option<Value>,
    parse_constant: Value,
    /// The members of the arrays and objects being decoded, innermost last: each container
    /// is built at its final size once its closing bracket is seen.
    stack: Gc<list::List>,
    /// The scanner's key cache: recently decoded keys, each in one of the two slots
    /// [`key_slot`] gives its bytes, so a repeated key needs no new string, hash or memo
    /// lookup, in this document or a later one.
    keys: Gc<list::List>,
}

/// One `scan_once` call's input and state.
struct Scan<'a, U: Units<'a>> {
    units: U,
    /// The string object `units` are the code points of.
    object: Gc<string::Str>,
    text: Value,
    config: Config,
    /// `CPython`'s memo, made when first needed: equal keys of one document are one object.
    /// It holds the keys that did not come from the key cache, and the ones evicted from it
    /// during this call.
    memo: Cell<Option<Gc<dict::Dict>>>,
    marker: core::marker::PhantomData<&'a ()>,
}

/// The first slot of the key cache for the key whose bytes are `body`; the other one is
/// `slot ^ 1`.
fn key_slot(body: &[u8]) -> usize {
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

impl<'a, U: Units<'a>> Scan<'a, U> {
    #[inline(always)]
    fn at(&self, index: usize, expected: u8) -> bool {
        self.units.get(index) == Some(u32::from(expected))
    }

    /// `scan_once_unicode`: one JSON term at `index`.
    fn scan_once(&self, rt: &mut Rt, index: usize) -> PyResult<(Value, usize)> {
        let units = self.units;
        let Some(first) = units.get(index) else {
            return Err(stop_iteration(rt, index as isize));
        };
        match u8::try_from(first) {
            Ok(b'"') => {
                let strict = self.config.strict;
                return scan_string(
                    rt,
                    units,
                    self.object,
                    self.text,
                    index as isize + 1,
                    strict,
                );
            }
            Ok(b'{') => {
                rt.check_native_stack(" while decoding a JSON object from a unicode string")?;
                return self.parse_object(rt, index + 1);
            }
            Ok(b'[') => {
                rt.check_native_stack(" while decoding a JSON array from a unicode string")?;
                return self.parse_array(rt, index + 1);
            }
            Ok(b'n') if units.starts_with(index, b"null") => {
                return Ok((Value::NONE, index + 4));
            }
            Ok(b't') if units.starts_with(index, b"true") => {
                return Ok((Value::TRUE, index + 4));
            }
            Ok(b'f') if units.starts_with(index, b"false") => {
                return Ok((Value::FALSE, index + 5));
            }
            Ok(b'N') if units.starts_with(index, b"NaN") => {
                return self.constant(rt, "NaN", index);
            }
            Ok(b'I') if units.starts_with(index, b"Infinity") => {
                return self.constant(rt, "Infinity", index);
            }
            Ok(b'-') if self.at(index + 1, b'I') && units.starts_with(index, b"-Infinity") => {
                return self.constant(rt, "-Infinity", index);
            }
            _ => {}
        }
        self.number(rt, index)
    }

    /// `_parse_constant`: `parse_constant(name)`.
    fn constant(&self, rt: &mut Rt, name: &'static str, index: usize) -> PyResult<(Value, usize)> {
        let name_value = intern::intern_static(rt, name)?;
        let value = rt.call(self.config.parse_constant, &[name_value])?;
        Ok((value, index + name.len()))
    }

    /// `_match_number_unicode`: the number at `start` (`start < len`).
    #[inline]
    fn number(&self, rt: &mut Rt, start: usize) -> PyResult<(Value, usize)> {
        let bytes = self.units.number_text(start);
        let Some(token) = number::scan(&bytes, 0) else {
            return Err(stop_iteration(rt, start as isize));
        };
        // SAFETY: the number grammar matches ASCII signs, digits, points and exponent marks.
        let text = unsafe { core::str::from_utf8_unchecked(&bytes[..token.end]) };
        let index = start + token.end;
        let custom = if token.is_float {
            self.config.parse_float
        } else {
            self.config.parse_int
        };
        if let Some(function) = custom {
            // CPython constructs the callback argument, even when the token spans the
            // entire input (in contrast to scanstring's PyUnicode_Substring).
            let argument =
                string::from_ascii_fn(rt, text.len(), |dst| dst.copy_from_slice(text.as_bytes()))?;
            let value = rt.call(function, &[argument])?;
            return Ok((value, index));
        }
        let value = if token.is_float {
            Value::from_f64(token.float(text))
        } else if let Some(small) = token.small_int() {
            int::from_i64(rt, small)?
        } else {
            int::from_str_radix(rt, text, 10)?
        };
        Ok((value, index))
    }

    /// `_parse_object_unicode`: the members after `{` at `index`.
    fn parse_object(&self, rt: &mut Rt, mut index: usize) -> PyResult<(Value, usize)> {
        let units = self.units;
        let pairs = !self.config.object_pairs_hook.is_none();
        let stack = self.config.stack;
        let base = list::len(stack);
        index = units.skip_whitespace(index);
        if !self.at(index, b'}') {
            loop {
                if !self.at(index, b'"') {
                    return Err(decode_error(
                        rt,
                        "Expecting property name enclosed in double quotes",
                        self.text,
                        index as isize,
                    ));
                }
                let (key, next) = self.member_key(rt, index + 1)?;
                index = units.skip_whitespace(next);
                if !self.at(index, b':') {
                    return Err(decode_error(
                        rt,
                        "Expecting ':' delimiter",
                        self.text,
                        index as isize,
                    ));
                }
                index = units.skip_whitespace(index + 1);
                let (value, next) = self.scan_once(rt, index)?;
                if pairs {
                    let item = tuple::from_slice(rt, &[key, value])?;
                    list::append(rt, stack, item)?;
                } else {
                    list::append(rt, stack, key)?;
                    list::append(rt, stack, value)?;
                }
                index = units.skip_whitespace(next);
                if self.at(index, b'}') {
                    break;
                }
                if !self.at(index, b',') {
                    return Err(decode_error(
                        rt,
                        "Expecting ',' delimiter",
                        self.text,
                        index as isize,
                    ));
                }
                let comma = index;
                index = units.skip_whitespace(index + 1);
                if self.at(index, b'}') {
                    return Err(decode_error(
                        rt,
                        "Illegal trailing comma before end of object",
                        self.text,
                        comma as isize,
                    ));
                }
            }
        }
        let next = index + 1;
        if pairs {
            let result = self.pop_list(rt, base)?;
            return Ok((rt.call(self.config.object_pairs_hook, &[result])?, next));
        }
        // The members in document order, so a repeated key keeps its first position and
        // its last value.
        let count = (list::len(stack) - base) / 2;
        let object = dict::with_capacity(rt, count)?;
        for member in 0..count {
            let key = list::item_at(stack, base + 2 * member).expect("member key");
            let value = list::item_at(stack, base + 2 * member + 1).expect("member value");
            dict::setitem(rt, object, key, value)?;
        }
        list::truncate(stack, base);
        let result = object.value(rt);
        if !self.config.object_hook.is_none() {
            return Ok((rt.call(self.config.object_hook, &[result])?, next));
        }
        Ok((result, next))
    }

    /// `_parse_array_unicode`: the items after `[` at `index`.
    fn parse_array(&self, rt: &mut Rt, mut index: usize) -> PyResult<(Value, usize)> {
        let units = self.units;
        let stack = self.config.stack;
        let base = list::len(stack);
        index = units.skip_whitespace(index);
        if !self.at(index, b']') {
            loop {
                // Arrays are mostly numbers: a digit starts nothing else.
                let (value, next) = match units.get(index) {
                    Some(first) if first.wrapping_sub(u32::from(b'0')) < 10 => {
                        self.number(rt, index)?
                    }
                    _ => self.scan_once(rt, index)?,
                };
                list::append(rt, stack, value)?;
                index = units.skip_whitespace(next);
                if self.at(index, b']') {
                    break;
                }
                if !self.at(index, b',') {
                    return Err(decode_error(
                        rt,
                        "Expecting ',' delimiter",
                        self.text,
                        index as isize,
                    ));
                }
                let comma = index;
                index = units.skip_whitespace(index + 1);
                if self.at(index, b']') {
                    return Err(decode_error(
                        rt,
                        "Illegal trailing comma before end of array",
                        self.text,
                        comma as isize,
                    ));
                }
            }
        }
        let result = self.pop_list(rt, base)?;
        if !self.config.array_hook.is_none() {
            return Ok((rt.call(self.config.array_hook, &[result])?, index + 1));
        }
        Ok((result, index + 1))
    }

    /// The key whose body starts at `start`, and the index after its closing quote: from the
    /// key cache when it holds the key, else decoded, memoized and cached.
    #[inline]
    fn member_key(&self, rt: &mut Rt, start: usize) -> PyResult<(Value, usize)> {
        let Some(body) = self
            .units
            .plain_body(start, self.config.strict)
            .filter(|body| body.len() <= KEY_CACHED)
        else {
            return self.memo_key(rt, start);
        };
        let keys = self.config.keys;
        let slot = key_slot(body);
        let held = |slot: usize| list::item_at(keys, slot).expect("a key cache slot");
        let is_key = |cached: Value| {
            Gc::<string::Str>::downcast(cached)
                .is_some_and(|text| string::narrow_units(&text) == Some(body))
        };
        for slot in [slot, slot ^ 1] {
            let cached = held(slot);
            if is_key(cached) {
                return Ok((cached, start + body.len() + 1));
            }
        }
        let (key, next) = self.memo_key(rt, start)?;
        // Into the free slot of the pair, else over the first one.
        let slot = if held(slot).is_none() || !held(slot ^ 1).is_none() {
            slot
        } else {
            slot ^ 1
        };
        let evicted = held(slot);
        if !evicted.is_none() {
            // The evicted key may be in this document: a later occurrence must find it.
            self.memoize(rt, evicted)?;
        }
        let slot = Value::int(slot as i64).expect("a small index");
        list::setitem(rt, keys, slot, key)?;
        Ok((key, next))
    }

    /// The key whose body starts at `start`, through the memo.
    fn memo_key(&self, rt: &mut Rt, start: usize) -> PyResult<(Value, usize)> {
        let strict = self.config.strict;
        let (key, next) = scan_string(
            rt,
            self.units,
            self.object,
            self.text,
            start as isize,
            strict,
        )?;
        Ok((self.memoize(rt, key)?, next))
    }

    /// `memo.setdefault(key, key)`: equal keys of one document are one object, as in
    /// `CPython`.
    fn memoize(&self, rt: &mut Rt, key: Value) -> PyResult<Value> {
        let memo = if let Some(memo) = self.memo.get() {
            memo
        } else {
            let memo = Gc::<dict::Dict>::downcast(dict::new(rt)?).expect("new dict");
            self.memo.set(Some(memo));
            memo
        };
        if let Some(existing) = dict::lookup(rt, memo, key)? {
            return Ok(existing);
        }
        dict::setitem(rt, memo, key, key)?;
        Ok(key)
    }

    /// A new list of the values pushed on the stack from `base` on, which it pops.
    fn pop_list(&self, rt: &mut Rt, base: usize) -> PyResult<Value> {
        let stack = self.config.stack;
        // SAFETY: only allocation happens while the slice is borrowed; the stack stays
        // rooted by this frame, and nothing else changes it.
        let members = unsafe { &list::items_slice(&stack)[base..] };
        let result = list::from_slice(rt, members)?;
        list::truncate(stack, base);
        Ok(result)
    }
}

fn field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("scanner instance").get(index)
}

fn set_field(rt: &Rt, this: Value, index: usize, value: Value) {
    rt.fields(this)
        .expect("scanner instance")
        .set(rt, index, value);
}

fn scanner_call(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    const NAME: &str = "scan_once";
    let bound = Bound::new(rt, NAME, ["string", "idx"], args, kwnames)?;
    let [text, index] = bound.values;
    if text.is_missing() {
        return Err(missing(rt, NAME, "string", 0));
    }
    if index.is_missing() {
        return Err(missing(rt, NAME, "idx", 1));
    }
    let index = numbers::index_isize(rt, index, Some(Exc::OverflowError))?;
    bound.finish(rt, NAME)?;
    let Some(string_object) = Gc::<string::Str>::downcast(text) else {
        return Err(not_a_string(rt, text));
    };
    if index < 0 {
        return Err(rt.raise(Exc::ValueError, "idx cannot be negative"));
    }
    let (value, next) = scan_at(rt, this, text, string_object, index as usize)?;
    let next = int::from_i64(rt, next as i64)?;
    tuple::from_slice(rt, &[value, next])
}

/// One `scan_once(text, index)` of the scanner `this`: the term at `index` of `string_object`
/// (the string `text`) and the index after it.
fn scan_at(
    rt: &mut Rt,
    this: Value,
    text: Value,
    string_object: Gc<string::Str>,
    index: usize,
) -> PyResult<(Value, usize)> {
    let keys = if let Some(keys) = Gc::<list::List>::downcast(field(rt, this, KEYS)) {
        keys
    } else {
        let keys = list::from_slice(rt, &[Value::NONE; KEY_SLOTS])?;
        set_field(rt, this, KEYS, keys);
        Gc::<list::List>::downcast(keys).expect("new list")
    };
    // A call that starts inside this one (a hook that decodes with the same decoder) finds
    // no scratch list and makes its own.
    let stack = if let Some(stack) = Gc::<list::List>::downcast(field(rt, this, STACK)) {
        set_field(rt, this, STACK, Value::NONE);
        stack
    } else {
        Gc::<list::List>::downcast(list::from_slice(rt, &[])?).expect("new list")
    };
    let custom_parser = |index, builtin| {
        let parser = field(rt, this, index);
        (parser != rt.ty(builtin).value(rt)).then_some(parser)
    };
    let config = Config {
        strict: field(rt, this, STRICT) == Value::TRUE,
        object_hook: field(rt, this, OBJECT_HOOK),
        object_pairs_hook: field(rt, this, OBJECT_PAIRS_HOOK),
        array_hook: field(rt, this, ARRAY_HOOK),
        parse_float: custom_parser(PARSE_FLOAT, BuiltinType::Float),
        parse_int: custom_parser(PARSE_INT, BuiltinType::Int),
        parse_constant: field(rt, this, PARSE_CONSTANT),
        stack,
        keys,
    };
    let result = match string::narrow_units(&string_object) {
        Some(bytes) => scan_units(rt, Narrow(bytes), string_object, text, config, index),
        None => scan_units(rt, Wide(string_object), string_object, text, config, index),
    };
    // An error leaves the members read so far behind.
    list::truncate(stack, 0);
    if list::capacity(stack) <= STACK_KEPT {
        set_field(rt, this, STACK, stack.value(rt));
    }
    result
}

/// [`Scan::scan_once`] at `index` of `units`, the code points of the string `text`.
fn scan_units<'a, U: Units<'a>>(
    rt: &mut Rt,
    units: U,
    object: Gc<string::Str>,
    text: Value,
    config: Config,
    index: usize,
) -> PyResult<(Value, usize)> {
    let scan = Scan {
        units,
        object,
        text,
        config,
        memo: Cell::new(None),
        marker: core::marker::PhantomData,
    };
    scan.scan_once(rt, index)
}

/// The native scanner of `decoder` when its `decode` needs no call back into Python: its
/// `raw_decode` is `raw_decode` (found on the class and not shadowed by an instance
/// attribute), and its `scan_once` is an instance attribute holding a [`ScannerObject`].
fn plain_scanner(rt: &mut Rt, decoder: Value, raw_decode: Value) -> PyResult<Option<Value>> {
    let ty = rt.type_of(decoder);
    if ty.has_flags(TypeFlags::CUSTOM_GETATTRIBUTE) {
        return Ok(None);
    }
    let method = intern::intern_static(rt, "raw_decode")?;
    let scan_once = intern::intern_static(rt, "scan_once")?;
    let on_class =
        |name: Value| mro::lookup_cached(rt, ty, Gc::<string::Str>::downcast(name).expect("name"));
    if on_class(method) != Some(raw_decode) || on_class(scan_once).is_some() {
        return Ok(None);
    }
    if attrs::instance_attribute(rt, decoder, method)?.is_some() {
        return Ok(None);
    }
    Ok(attrs::instance_attribute(rt, decoder, scan_once)?
        .filter(|scanner| native::get::<ScannerObject>(scanner).is_some()))
}

/// `JSONDecodeError("Expecting value", text, stop.value)` raised `from None` while handling
/// the `StopIteration` `stop`, as `JSONDecoder.raw_decode` raises it.
fn expecting_value(rt: &mut Rt, text: Value, stop: Value) -> PyResult<Value> {
    let name = intern::intern_static(rt, "value")?;
    let position = attribute::getattr(rt, stop, name)?;
    let error = decode_error_instance(rt, "Expecting value", text, position)?;
    for (name, value) in [("__context__", stop), ("__suppress_context__", Value::TRUE)] {
        let name = intern::intern_static(rt, name)?;
        attribute::setattr(rt, error, name, value)?;
    }
    Ok(error)
}

/// The index of the first code point of `text` at or after `index` that is not JSON
/// whitespace.
fn skip_whitespace(text: Gc<string::Str>, index: usize) -> usize {
    match string::narrow_units(&text) {
        Some(bytes) => Narrow(bytes).skip_whitespace(index),
        None => Wide(text).skip_whitespace(index),
    }
}

/// `_json.decode(decoder, s, raw_decode)`, the body of x2's `JSONDecoder.decode(s)` (ADR
/// 0165): the document `s` holds between optional whitespace, decoded by the decoder's native
/// scanner with the errors `decode` and `raw_decode` raise.
///
/// Returns `raw_decode` itself, having done nothing, when `s` is not a `str` or the decoder
/// is not [`plain_scanner`]'s kind; the caller then runs the Python implementation.
pub(super) fn decode(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (decoder, text, raw_decode) = (args[0], args[1], args[2]);
    let Some(string_object) = Gc::<string::Str>::downcast(text) else {
        return Ok(raw_decode);
    };
    let Some(scanner) = plain_scanner(rt, decoder, raw_decode)? else {
        return Ok(raw_decode);
    };
    let start = skip_whitespace(string_object, 0);
    let (value, next) = match scan_at(rt, scanner, text, string_object, start) {
        Ok(found) => found,
        Err(_) if rt.pending_matches(Exc::StopIteration) => {
            let stop = rt.take_exception();
            return Err(match expecting_value(rt, text, stop) {
                Ok(error) => rt.raise_value(error),
                Err(raised) => raised,
            });
        }
        Err(raised) => return Err(raised),
    };
    let end = skip_whitespace(string_object, next);
    if end != string::len(string_object) {
        return Err(decode_error(rt, "Extra data", text, end as isize));
    }
    Ok(value)
}

fn scanner_new(rt: &mut Rt, class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    const NAME: &str = "make_scanner";
    let bound = Bound::new(rt, NAME, ["context"], args, kwnames)?;
    let [context] = bound.values;
    if context.is_missing() {
        return Err(missing(rt, NAME, "context", 0));
    }
    bound.finish(rt, NAME)?;
    let class = Gc::<Type>::downcast(class).expect("__new__ class");
    let scanner = native::alloc(rt, class, ScannerObject)?;
    for index in [KEYS, STACK] {
        set_field(rt, scanner, index, Value::NONE);
    }
    for (index, attribute_name) in ATTRIBUTES.into_iter().enumerate() {
        let name = intern::intern_static(rt, attribute_name)?;
        let mut value = attribute::getattr(rt, context, name)?;
        if index == STRICT {
            value = Value::from_bool(numbers::truthy(rt, value)?);
        }
        set_field(rt, scanner, index, value);
    }
    Ok(scanner)
}

static SCANNER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(scanner_new)),
    MethodDef::method("__call__", NativeFn::Keywords(scanner_call))
        .with_doc("Call self as a function."),
];

/// Creates the `_json.Scanner` type, published as `make_scanner`.
pub(super) fn install(vm: &mut VmThread) -> PyResult<Value> {
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "Scanner",
            module: "_json",
            doc: Some("JSON scanner object"),
            layout: native::layout(FIELDS as u16),
            flags: TypeFlags::NONE,
            methods: SCANNER_METHODS,
        },
        &[],
    )?;
    let namespace = Gc::<dict::Dict>::downcast(ty.dict.get()).expect("type dict");
    for (index, member_name) in ATTRIBUTES.into_iter().enumerate() {
        let name = intern::intern_static(&mut vm.rt, member_name)?;
        // CPython documents every member with its own name except the two hooks added later.
        let doc = if index == OBJECT_PAIRS_HOOK || index == ARRAY_HOOK {
            Value::NONE
        } else {
            name
        };
        let member = descr::new_native_member(
            &mut vm.rt,
            ty,
            name,
            index as u16,
            MemberAccess::ReadOnly,
            doc,
        )?;
        dict::setitem(&mut vm.rt, namespace, name, member)?;
    }
    slots::type_modified(&mut vm.rt, ty, slots::Change::Attribute)?;
    Ok(ty.value(&vm.rt))
}
