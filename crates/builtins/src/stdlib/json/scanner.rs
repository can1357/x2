//! `_json.Scanner` (`make_scanner`) and `scanstring`: `CPython`'s recursive-descent JSON
//! decoder over the code points of one string.

use std::borrow::Cow;
use std::cell::Cell;
use std::ops::Range;

use abi::Value;
use objects::descr::{self, MemberAccess};
use objects::native::{self, NativeObject};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, attribute, attrs,
    dict, int, intern, list, mro, number, slots, string, tuple,
};
use vm::VmThread;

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

/// Identifies `_json.Scanner` instances; the configuration lives in the instance fields.
struct ScannerObject;

// SAFETY: a unit payload: no GC references, owned resources or destructor.
unsafe impl NativeObject for ScannerObject {}

const fn is_whitespace(c: u32) -> bool {
    matches!(c, 0x20 | 0x09 | 0x0a | 0x0d)
}

/// The high bit of every byte of `word` that is zero (exact, no borrow between bytes).
const fn zero_bytes(word: u64) -> u64 {
    const LOW7: u64 = u64::from_ne_bytes([0x7f; 8]);
    !(((word & LOW7) + LOW7) | word | LOW7)
}

/// The high bit of every byte of `word` that is not JSON whitespace.
const fn non_whitespace_bytes(word: u64) -> u64 {
    const fn splat(byte: u8) -> u64 {
        u64::from_ne_bytes([byte; 8])
    }
    let whitespace = zero_bytes(word ^ splat(b' '))
        | zero_bytes(word ^ splat(b'\n'))
        | zero_bytes(word ^ splat(b'\r'))
        | zero_bytes(word ^ splat(b'\t'));
    !whitespace & splat(0x80)
}

/// The index of the first non-whitespace byte of `bytes` at or after `index`, eight bytes
/// at a time: indented documents put long runs of spaces between tokens.
fn skip_byte_whitespace(bytes: &[u8], mut index: usize) -> usize {
    match bytes.get(index) {
        Some(&c) if is_whitespace(u32::from(c)) => index += 1,
        _ => return index,
    }
    while let Some(chunk) = bytes.get(index..index + 8) {
        let word = u64::from_le_bytes(chunk.try_into().expect("eight bytes"));
        let other = non_whitespace_bytes(word);
        if other != 0 {
            return index + (other.trailing_zeros() / 8) as usize;
        }
        index += 8;
    }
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

/// `_match_number_unicode`'s grammar over the `len` code points `point` reads, from `start`
/// (`start < len`): the end of the number and whether it is a float, or `None` when no
/// number starts there.
#[inline(always)]
#[expect(
    clippy::suspicious_operation_groupings,
    reason = "`index < end` bounds the `digit(index + 1)` look-ahead"
)]
fn match_number(len: usize, point: impl Fn(usize) -> u32, start: usize) -> Option<(usize, bool)> {
    let end = len - 1;
    let digit = |index: usize| (0x30..=0x39).contains(&point(index));
    let mut index = start;
    if point(index) == u32::from(b'-') {
        index += 1;
        if index > end {
            return None;
        }
    }
    if (0x31..=0x39).contains(&point(index)) {
        index += 1;
        while index <= end && digit(index) {
            index += 1;
        }
    } else if point(index) == u32::from(b'0') {
        index += 1;
    } else {
        return None;
    }
    let mut is_float = false;
    if index < end && point(index) == u32::from(b'.') && digit(index + 1) {
        is_float = true;
        index += 2;
        while index <= end && digit(index) {
            index += 1;
        }
    }
    if index < end && matches!(point(index), 0x45 | 0x65) {
        let exponent_start = index;
        index += 1;
        if index < end && matches!(point(index), 0x2b | 0x2d) {
            index += 1;
        }
        while index <= end && digit(index) {
            index += 1;
        }
        if digit(index - 1) {
            is_float = true;
        } else {
            index = exponent_start;
        }
    }
    Some((index, is_float))
}

/// Python string indices address code units (never UTF-8 offsets). Latin-1 input
/// therefore also gives us contiguous, borrowable ASCII number tokens.
#[derive(Clone, Copy)]
pub(super) struct Input<'a> {
    object: Gc<string::Str>,
    bytes: Option<&'a [u8]>,
}

impl<'a> Input<'a> {
    pub(super) fn new(object: &'a Gc<string::Str>) -> Self {
        Self {
            object: *object,
            bytes: string::narrow_units(object),
        }
    }

    fn len(self) -> usize {
        string::len(self.object)
    }

    /// The index of the first code point at or after `index` that is not JSON whitespace.
    fn skip_whitespace(self, mut index: usize) -> usize {
        if let Some(bytes) = self.bytes {
            return skip_byte_whitespace(bytes, index);
        }
        let len = self.len();
        while index < len && is_whitespace(self.point(index)) {
            index += 1;
        }
        index
    }

    fn point(self, index: usize) -> u32 {
        match self.bytes {
            Some(bytes) => u32::from(bytes[index]),
            None => string::code_point_at(self.object, index),
        }
    }

    fn append(self, range: Range<usize>, out: &mut Vec<u32>) {
        if let Some(bytes) = self.bytes {
            out.extend(bytes[range].iter().copied().map(u32::from));
        } else {
            out.extend(range.map(|i| string::code_point_at(self.object, i)));
        }
    }

    /// Called only on a span matched by the ASCII number grammar.
    fn number_text(self, range: Range<usize>) -> Cow<'a, str> {
        match self.bytes {
            Some(bytes) => {
                // SAFETY: every matched unit is an ASCII sign, digit, point, or E/e.
                Cow::Borrowed(unsafe { core::str::from_utf8_unchecked(&bytes[range]) })
            }
            None => Cow::Owned(
                range
                    .map(|i| char::from(string::code_point_at(self.object, i) as u8))
                    .collect(),
            ),
        }
    }
}

/// `scanstring_unicode`: decodes the JSON string whose body starts at `end` (just after
/// the opening quote) and returns it with the index after the closing quote.
pub(super) fn scanstring(
    rt: &mut Rt,
    points: Input<'_>,
    text: Value,
    end: isize,
    strict: bool,
) -> PyResult<(Value, usize)> {
    let len = points.len();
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
        while next < len {
            c = points.point(next);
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
                let value = string::substring(rt, points.object, end, next)?;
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
        points.append(end..next, &mut chunks);
        written = true;
        next += 1;
        if c == u32::from(b'"') {
            end = next;
            break;
        }
        if next == len {
            return Err(decode_error(
                rt,
                "Unterminated string starting at",
                text,
                begin,
            ));
        }
        c = points.point(next);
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
                let Some(value) = hex_value(points.point(i)) else {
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
                && points.point(next) == u32::from(b'\\')
                && points.point(next + 1) == u32::from(b'u')
            {
                end += 6;
                let mut low = 0;
                for i in next + 2..end {
                    let Some(value) = hex_value(points.point(i)) else {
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

/// One `scan_once` call's input and configuration.
struct Scan<'a> {
    points: Input<'a>,
    text: Value,
    strict: bool,
    object_hook: Value,
    object_pairs_hook: Value,
    array_hook: Value,
    parse_float: Option<Value>,
    parse_int: Option<Value>,
    parse_constant: Value,
    memo: Gc<dict::Dict>,
    /// The members of the arrays and objects being decoded, innermost last: each container
    /// is built at its final size once its closing bracket is seen.
    stack: Gc<list::List>,
    /// Recently memoized keys by their bytes in the input, so a repeated key needs no new
    /// string or memo lookup. Each key is also in `memo`, which keeps it alive.
    keys: [Cell<CachedKey>; KEY_SLOTS],
}

/// Entries of [`Scan::keys`], a direct-mapped cache.
const KEY_SLOTS: usize = 64;

/// A memoized key and the input bytes `start..start + len` it was decoded from.
#[derive(Clone, Copy)]
struct CachedKey {
    start: usize,
    len: usize,
    key: Value,
}

impl CachedKey {
    /// An entry no key matches.
    const EMPTY: Self = Self {
        start: 0,
        len: usize::MAX,
        key: Value::NONE,
    };
}

/// The [`Scan::keys`] slot of the key whose input bytes are `body`.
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

impl Scan<'_> {
    fn skip_whitespace(&self, index: usize) -> usize {
        self.points.skip_whitespace(index)
    }

    fn at(&self, index: usize, expected: u8) -> bool {
        index < self.points.len() && self.points.point(index) == u32::from(expected)
    }

    fn matches(&self, index: usize, word: &str) -> bool {
        if let Some(bytes) = self.points.bytes {
            bytes[index..].starts_with(word.as_bytes())
        } else {
            word.bytes().enumerate().all(|(i, c)| self.at(index + i, c))
        }
    }

    /// `scan_once_unicode`: one JSON term at `index`.
    fn scan_once(&self, rt: &mut Rt, index: usize) -> PyResult<(Value, usize)> {
        let length = self.points.len();
        if index >= length {
            return Err(stop_iteration(rt, index as isize));
        }
        match u8::try_from(self.points.point(index)) {
            Ok(b'"') => {
                return scanstring(rt, self.points, self.text, index as isize + 1, self.strict);
            }
            Ok(b'{') => {
                rt.check_native_stack(" while decoding a JSON object from a unicode string")?;
                return self.parse_object(rt, index + 1);
            }
            Ok(b'[') => {
                rt.check_native_stack(" while decoding a JSON array from a unicode string")?;
                return self.parse_array(rt, index + 1);
            }
            Ok(b'n') if index + 3 < length && self.matches(index + 1, "ull") => {
                return Ok((Value::NONE, index + 4));
            }
            Ok(b't') if index + 3 < length && self.matches(index + 1, "rue") => {
                return Ok((Value::TRUE, index + 4));
            }
            Ok(b'f') if index + 4 < length && self.matches(index + 1, "alse") => {
                return Ok((Value::FALSE, index + 5));
            }
            Ok(b'N') if index + 2 < length && self.matches(index + 1, "aN") => {
                return self.constant(rt, "NaN", index);
            }
            Ok(b'I') if index + 7 < length && self.matches(index + 1, "nfinity") => {
                return self.constant(rt, "Infinity", index);
            }
            Ok(b'-') if index + 8 < length && self.matches(index + 1, "Infinity") => {
                return self.constant(rt, "-Infinity", index);
            }
            _ => {}
        }
        self.number(rt, index)
    }

    /// `_parse_constant`: `parse_constant(name)`.
    fn constant(&self, rt: &mut Rt, name: &'static str, index: usize) -> PyResult<(Value, usize)> {
        let name_value = intern::intern_static(rt, name)?;
        let value = rt.call(self.parse_constant, &[name_value])?;
        Ok((value, index + name.len()))
    }

    /// `_match_number_unicode`.
    fn number(&self, rt: &mut Rt, start: usize) -> PyResult<(Value, usize)> {
        let points = self.points;
        let matched = match points.bytes {
            Some(bytes) => match_number(bytes.len(), |i| u32::from(bytes[i]), start),
            None => match_number(points.len(), |i| points.point(i), start),
        };
        let Some((index, is_float)) = matched else {
            return Err(stop_iteration(rt, start as isize));
        };
        let custom = if is_float {
            self.parse_float
        } else {
            self.parse_int
        };
        if let Some(function) = custom {
            // CPython constructs the callback argument, even when the token spans the
            // entire input (in contrast to scanstring's PyUnicode_Substring).
            let text = string::from_ascii_fn(rt, index - start, |dst| {
                if let Some(bytes) = points.bytes {
                    dst.copy_from_slice(&bytes[start..index]);
                } else {
                    for (unit, i) in dst.iter_mut().zip(start..index) {
                        *unit = points.point(i) as u8;
                    }
                }
            })?;
            let value = rt.call(function, &[text])?;
            return Ok((value, index));
        }
        let text = points.number_text(start..index);
        let value = if is_float {
            Value::from_f64(text.parse::<f64>().expect("JSON float grammar"))
        } else if let Ok(small) = text.parse::<i64>() {
            int::from_i64(rt, small)?
        } else {
            int::from_str_radix(rt, &text, 10)?
        };
        Ok((value, index))
    }

    /// `_parse_object_unicode`: the members after `{` at `index`.
    fn parse_object(&self, rt: &mut Rt, mut index: usize) -> PyResult<(Value, usize)> {
        let pairs = !self.object_pairs_hook.is_none();
        let stack = self.stack;
        let base = list::len(stack);
        index = self.skip_whitespace(index);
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
                index = self.skip_whitespace(next);
                if !self.at(index, b':') {
                    return Err(decode_error(
                        rt,
                        "Expecting ':' delimiter",
                        self.text,
                        index as isize,
                    ));
                }
                index = self.skip_whitespace(index + 1);
                let (value, next) = self.scan_once(rt, index)?;
                if pairs {
                    let item = tuple::from_slice(rt, &[key, value])?;
                    list::append(rt, stack, item)?;
                } else {
                    list::append(rt, stack, key)?;
                    list::append(rt, stack, value)?;
                }
                index = self.skip_whitespace(next);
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
                index = self.skip_whitespace(index + 1);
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
            return Ok((rt.call(self.object_pairs_hook, &[result])?, next));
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
        if !self.object_hook.is_none() {
            return Ok((rt.call(self.object_hook, &[result])?, next));
        }
        Ok((result, next))
    }

    /// `_parse_array_unicode`: the items after `[` at `index`.
    fn parse_array(&self, rt: &mut Rt, mut index: usize) -> PyResult<(Value, usize)> {
        let base = list::len(self.stack);
        index = self.skip_whitespace(index);
        if !self.at(index, b']') {
            loop {
                let (value, next) = self.scan_once(rt, index)?;
                list::append(rt, self.stack, value)?;
                index = self.skip_whitespace(next);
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
                index = self.skip_whitespace(index + 1);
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
        if !self.at(index, b']') {
            let last = self.points.len() as isize - 1;
            return Err(decode_error(rt, "Expecting value", self.text, last));
        }
        let result = self.pop_list(rt, base)?;
        if !self.array_hook.is_none() {
            return Ok((rt.call(self.array_hook, &[result])?, index + 1));
        }
        Ok((result, index + 1))
    }

    /// The memoized key whose body starts at `start`, and the index after its closing quote.
    /// A key without escapes that [`Self::keys`] holds skips the decoding and the memo.
    fn member_key(&self, rt: &mut Rt, start: usize) -> PyResult<(Value, usize)> {
        let Some(bytes) = self.points.bytes else {
            return self.memo_key(rt, start);
        };
        let mut end = start;
        while let Some(&c) = bytes.get(end) {
            if c == b'"' {
                break;
            }
            if c == b'\\' || (c < 0x20 && self.strict) {
                return self.memo_key(rt, start);
            }
            end += 1;
        }
        if end >= bytes.len() {
            // Unterminated: scanstring raises.
            return self.memo_key(rt, start);
        }
        let body = &bytes[start..end];
        let slot = &self.keys[key_slot(body)];
        let cached = slot.get();
        if cached.len == body.len()
            && bytes.get(cached.start..cached.start + cached.len) == Some(body)
        {
            return Ok((cached.key, end + 1));
        }
        let (key, next) = self.memo_key(rt, start)?;
        slot.set(CachedKey {
            start,
            len: body.len(),
            key,
        });
        Ok((key, next))
    }

    /// `scanstring` of the key whose body starts at `start`, through the memo: equal keys of
    /// one document are one object, as in `CPython`.
    fn memo_key(&self, rt: &mut Rt, start: usize) -> PyResult<(Value, usize)> {
        let (key, next) = scanstring(rt, self.points, self.text, start as isize, self.strict)?;
        let key = if let Some(existing) = dict::lookup(rt, self.memo, key)? {
            existing
        } else {
            dict::setitem(rt, self.memo, key, key)?;
            key
        };
        Ok((key, next))
    }

    /// A new list of the values pushed on [`Self::stack`] from `base` on, which it pops.
    fn pop_list(&self, rt: &mut Rt, base: usize) -> PyResult<Value> {
        // SAFETY: only allocation happens while the slice is borrowed; the stack stays
        // rooted by this frame, and nothing else changes it.
        let members = unsafe { &list::items_slice(&self.stack)[base..] };
        let result = list::from_slice(rt, members)?;
        list::truncate(self.stack, base);
        Ok(result)
    }
}

fn field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("scanner instance").get(index)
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
    let index = number::index_isize(rt, index, Some(Exc::OverflowError))?;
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
    let memo = dict::new(rt)?;
    let stack = list::from_slice(rt, &[])?;
    let custom_parser = |index, builtin| {
        let parser = field(rt, this, index);
        (parser != rt.ty(builtin).value(rt)).then_some(parser)
    };
    let scan = Scan {
        points: Input::new(&string_object),
        text,
        strict: field(rt, this, STRICT) == Value::TRUE,
        object_hook: field(rt, this, OBJECT_HOOK),
        object_pairs_hook: field(rt, this, OBJECT_PAIRS_HOOK),
        array_hook: field(rt, this, ARRAY_HOOK),
        parse_float: custom_parser(PARSE_FLOAT, BuiltinType::Float),
        parse_int: custom_parser(PARSE_INT, BuiltinType::Int),
        parse_constant: field(rt, this, PARSE_CONSTANT),
        memo: Gc::<dict::Dict>::downcast(memo).expect("new dict"),
        stack: Gc::<list::List>::downcast(stack).expect("new list"),
        keys: [const { Cell::new(CachedKey::EMPTY) }; KEY_SLOTS],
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
    let points = Input::new(&string_object);
    let start = points.skip_whitespace(0);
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
    let end = points.skip_whitespace(next);
    if end != points.len() {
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
    for (index, attribute_name) in ATTRIBUTES.into_iter().enumerate() {
        let name = intern::intern_static(rt, attribute_name)?;
        let mut value = attribute::getattr(rt, context, name)?;
        if index == STRICT {
            value = Value::from_bool(number::truthy(rt, value)?);
        }
        rt.fields(scanner)
            .expect("scanner instance")
            .set(rt, index, value);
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
            layout: native::layout(ATTRIBUTES.len() as u16),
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
