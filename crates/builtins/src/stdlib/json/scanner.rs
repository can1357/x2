//! `_json.Scanner` (`make_scanner`) and `scanstring`: `CPython`'s recursive-descent JSON
//! decoder over the code points of one string.
//!
//! The decoder is written once over [`Units`] and compiled twice: for one-byte strings
//! ([`Narrow`], a byte slice: whitespace skipped sixteen bytes at a time, repeated keys
//! answered from the scanner's key cache) and for wider ones ([`Wide`]). Numbers are read in
//! one pass ([`number`]).

use std::borrow::Cow;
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

use objects::json::{
    KEY_CACHED, KEY_SLOTS, is_whitespace, key_slot, number, plain_body, same_bytes,
    skip_whitespace_run,
};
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
/// The field of the key cache, a list made by the scanner's first call: [`KEY_SLOTS`]
/// strings or `None`s, then [`LAYOUTS`] windows of object layouts ([`Scan::layout`]).
const KEYS: usize = 7;
/// Object layouts the key cache list holds after its keys: pairs of windows, each the keys,
/// their literal template and their count.
const LAYOUTS: usize = 16;
/// The most members of an object built from a cached layout.
const LAYOUT_KEYS: usize = 8;
/// After the key slots and layout windows: per nesting depth, the layout window last used
/// there ([`Scan::hint`]).
const HINTS: usize = KEY_SLOTS + LAYOUTS * (LAYOUT_KEYS + 2);
const HINT_DEPTHS: usize = 8;
/// The length of the key cache list.
const KEY_CACHE: usize = HINTS + HINT_DEPTHS;
/// The field of the scratch list the last call left for the next: `None` during a call, and
/// after one that grew the list past [`STACK_KEPT`] items.
const STACK: usize = 8;
/// Instance fields: [`ATTRIBUTES`], [`KEYS`] and [`STACK`].
const FIELDS: usize = 9;

/// The largest capacity of a scratch list that is kept for the scanner's next call.
const STACK_KEPT: usize = 1024;

/// Identifies `_json.Scanner` instances; the configuration lives in the instance fields.
struct ScannerObject;

// SAFETY: a unit payload: no GC references, owned resources or destructor.
unsafe impl NativeObject for ScannerObject {}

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
    fn starts_with<const N: usize>(self, index: usize, word: &[u8; N]) -> bool;

    /// Appends the code points of `range` to `out`.
    fn extend(self, range: Range<usize>, out: &mut Vec<u32>);

    /// ASCII bytes that start with the number token at `start` (`start < len()`) if one
    /// starts there: at least every character a number can hold, from `start` on.
    fn number_text(self, start: usize) -> Cow<'a, [u8]>;

    /// [`Self::number_text`] when it borrows the string's own bytes.
    fn narrow_text(self, start: usize) -> Option<&'a [u8]>;

    /// The next quote, backslash, strict control character or end of input.
    #[inline]
    fn string_stop(self, mut index: usize, strict: bool) -> usize {
        while let Some(cp) = self.get(index) {
            if cp == u32::from(b'"') || cp == u32::from(b'\\') || (strict && cp < 0x20) {
                break;
            }
            index += 1;
        }
        index
    }

    /// The bytes of the string body at `start` when it needs no decoding: closed by a quote
    /// before any backslash and, with `strict`, any control character.
    fn plain_body(self, start: usize, strict: bool) -> Option<&'a [u8]>;
}

/// Out-of-line SIMD scan for multi-byte whitespace runs so container loops stay compact
/// and keep their registers free.
#[inline(never)]
fn skip_whitespace_narrow(bytes: &[u8], index: usize) -> usize {
    skip_whitespace_run(bytes, index)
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
            Some(&byte) if is_whitespace(u32::from(byte)) => match self.0.get(index + 1) {
                Some(&next) if is_whitespace(u32::from(next)) => {
                    skip_whitespace_narrow(self.0, index + 2)
                }
                _ => index + 1,
            },
            _ => index,
        }
    }

    #[inline(always)]
    fn starts_with<const N: usize>(self, index: usize, word: &[u8; N]) -> bool {
        // A fixed-size compare: one or two loads, no `memcmp` call.
        self.0.get(index..).and_then(<[u8]>::first_chunk::<N>) == Some(word)
    }

    fn extend(self, range: Range<usize>, out: &mut Vec<u32>) {
        out.extend(self.0[range].iter().copied().map(u32::from));
    }

    #[inline(always)]
    fn number_text(self, start: usize) -> Cow<'a, [u8]> {
        Cow::Borrowed(&self.0[start..])
    }

    #[inline(always)]
    fn narrow_text(self, start: usize) -> Option<&'a [u8]> {
        self.0.get(start..)
    }

    #[inline(always)]
    fn string_stop(self, start: usize, strict: bool) -> usize {
        start + objects::json::string_stop(&self.0[start..], strict)
    }

    #[inline(always)]
    fn plain_body(self, start: usize, strict: bool) -> Option<&'a [u8]> {
        plain_body(self.0, start, strict)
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

    fn starts_with<const N: usize>(self, index: usize, word: &[u8; N]) -> bool {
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

    fn narrow_text(self, _start: usize) -> Option<&'a [u8]> {
        None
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
        let mut next = units.string_stop(end, strict);
        let mut c = units.get(next).unwrap_or(u32::MAX);
        if c < 0x20 && strict {
            return Err(decode_error(rt, "Invalid control character at", text, next as isize));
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

/// One `scan_once` call's input and state. Keeping `index` here lets every decoding method
/// return `PyResult<Value>` in registers instead of a 24-byte `(Value, usize)` through sret.
struct Scan<'a, U: Units<'a>> {
    units: U,
    /// The current code-point offset into `units`.
    index: usize,
    /// The string object `units` are the code points of.
    object: Gc<string::Str>,
    /// Whether `object` is pure ASCII (every narrow byte is `< 0x80`).
    ascii: bool,
    text: Value,
    config: Config,
    /// Current container nesting depth (0 at document root), used for layout hints.
    depth: usize,
    /// Set whenever a `parse_constant` callback ran (could re-entrantly mutate `config.keys`).
    callback_ran: bool,
    /// `CPython`'s memo, made when first needed: equal keys of one document are one object.
    /// It holds the keys that did not come from the key cache, and the ones evicted from it
    /// during this call.
    memo: Option<Gc<dict::Dict>>,
    marker: core::marker::PhantomData<&'a ()>,
}

impl<'a, U: Units<'a>> Scan<'a, U> {
    #[inline(always)]
    fn at(&self, index: usize, expected: u8) -> bool {
        self.units.get(index) == Some(u32::from(expected))
    }

    /// `scan_once_unicode`: one JSON term at `self.index`. Short integers and the three
    /// words are decoded inline in registers; strings, floats/big ints, containers and the
    /// rest go to out-of-line helpers so container loops stay small and spill-free.
    #[inline(always)]
    fn scan_once(&mut self, rt: &mut Rt) -> PyResult<Value> {
        let units = self.units;
        let index = self.index;
        match units.get(index) {
            Some(0x22) => self.string(rt),
            Some(0x2d) if self.at(index + 1, b'I') => self.rare(rt),
            Some(first) if first.wrapping_sub(u32::from(b'0')) < 10 || first == 0x2d => {
                if self.config.parse_int.is_none()
                    && let Some(value) = self.short_int()
                {
                    return Ok(value);
                }
                self.number(rt)
            }
            Some(0x7b) => {
                self.index = index + 1;
                self.object_at(rt)
            }
            Some(0x5b) => {
                self.index = index + 1;
                self.array_at(rt)
            }
            Some(0x6e) if units.starts_with(index, b"null") => {
                self.index = index + 4;
                Ok(Value::NONE)
            }
            Some(0x74) if units.starts_with(index, b"true") => {
                self.index = index + 4;
                Ok(Value::TRUE)
            }
            Some(0x66) if units.starts_with(index, b"false") => {
                self.index = index + 5;
                Ok(Value::FALSE)
            }
            _ => self.rare(rt),
        }
    }

    /// Consumes a short integer token (at most 14 digits, magnitude `< 2^46`) directly into
    /// an immediate `Value::int`; returns `None` with `self.index` unchanged for floats,
    /// larger integers, wide inputs or malformed tokens.
    #[inline(always)]
    fn short_int(&mut self) -> Option<Value> {
        let bytes = self.units.narrow_text(self.index)?;
        let negative = bytes.first() == Some(&b'-');
        let start = usize::from(negative);
        let first = *bytes.get(start)?;
        if !first.is_ascii_digit() {
            return None;
        }
        let mut end = start + 1;
        let mut n = u64::from(first - b'0');
        if first != b'0' {
            while let Some(&c) = bytes.get(end)
                && c.is_ascii_digit()
            {
                if end - start == 14 {
                    return None;
                }
                n = n * 10 + u64::from(c - b'0');
                end += 1;
            }
        }
        if matches!(bytes.get(end), Some(b'.' | b'e' | b'E')) || n >= (1 << 46) {
            return None;
        }
        let value = Value::int(if negative { -(n as i64) } else { n as i64 })?;
        self.index += end;
        Some(value)
    }

    /// [`Self::scan_once`] of the end of input, the `parse_constant` names and anything else
    /// (which [`Self::number`] rejects).
    #[cold]
    #[inline(never)]
    fn rare(&mut self, rt: &mut Rt) -> PyResult<Value> {
        let units = self.units;
        let index = self.index;
        match units.get(index) {
            None => Err(stop_iteration(rt, index as isize)),
            Some(0x4e) if units.starts_with(index, b"NaN") => self.constant(rt, "NaN"),
            Some(0x49) if units.starts_with(index, b"Infinity") => self.constant(rt, "Infinity"),
            Some(0x2d) if units.starts_with(index, b"-Infinity") => self.constant(rt, "-Infinity"),
            Some(_) => self.number(rt),
        }
    }

    /// The string whose opening quote is at `self.index`: an unescaped narrow body is copied
    /// directly without entering [`scan_string`].
    #[inline(never)]
    fn string(&mut self, rt: &mut Rt) -> PyResult<Value> {
        let start = self.index + 1;
        let strict = self.config.strict;
        if let Some(body) = self.units.plain_body(start, strict) {
            self.index = start + body.len() + 1;
            if self.ascii {
                // SAFETY: `self.object` is pure ASCII and stays rooted for this call.
                return unsafe { string::from_ascii_unchecked(rt, body) };
            }
            return string::from_latin1(rt, body);
        }
        let (value, next) =
            scan_string(rt, self.units, self.object, self.text, start as isize, strict)?;
        self.index = next;
        Ok(value)
    }

    /// The object whose members start at `self.index`, after the native stack check.
    #[inline(never)]
    fn object_at(&mut self, rt: &mut Rt) -> PyResult<Value> {
        rt.check_native_stack(" while decoding a JSON object from a unicode string")?;
        let depth = self.depth;
        self.depth = depth + 1;
        let result = self.parse_object(rt, depth);
        self.depth = depth;
        result
    }

    /// The array whose items start at `self.index`, after the native stack check.
    #[inline(never)]
    fn array_at(&mut self, rt: &mut Rt) -> PyResult<Value> {
        rt.check_native_stack(" while decoding a JSON array from a unicode string")?;
        let depth = self.depth;
        self.depth = depth + 1;
        let result = self.parse_array(rt);
        self.depth = depth;
        result
    }

    /// `_parse_constant`: `parse_constant(name)`.
    fn constant(&mut self, rt: &mut Rt, name: &'static str) -> PyResult<Value> {
        if super::traced_decode() {
            // `parse_constant` may be Python code: the trace body declines.
            return Err(rt.raise(Exc::ValueError, objects::ErrArg::Empty));
        }
        self.callback_ran = true;
        let name_value = intern::intern_static(rt, name)?;
        let value = rt.call(self.config.parse_constant, &[name_value])?;
        self.index += name.len();
        Ok(value)
    }

    /// `_match_number_unicode`: the number at `self.index` (`self.index < len`). Kept out of
    /// line so `number::scan`'s SWAR constants stay in registers without bloating containers.
    #[inline(never)]
    fn number(&mut self, rt: &mut Rt) -> PyResult<Value> {
        if let Some(bytes) = self.units.narrow_text(self.index)
            && let Some(token) = number::scan(bytes, 0)
        {
            if token.is_float {
                if self.config.parse_float.is_none()
                    && let Some(value) = token.short_float()
                {
                    self.index += token.end;
                    return Ok(Value::from_f64(value));
                }
            } else if self.config.parse_int.is_none()
                && let Some(value) = token.small_int().and_then(Value::int)
            {
                self.index += token.end;
                return Ok(value);
            }
        }
        self.number_slow(rt)
    }

    /// [`Self::number`] of a token it does not read directly, or of none.
    #[cold]
    #[inline(never)]
    fn number_slow(&mut self, rt: &mut Rt) -> PyResult<Value> {
        let start = self.index;
        let bytes = self.units.number_text(start);
        let Some(token) = number::scan(&bytes, 0) else {
            return Err(stop_iteration(rt, start as isize));
        };
        // SAFETY: the number grammar matches ASCII signs, digits, points and exponent marks.
        let text = unsafe { core::str::from_utf8_unchecked(&bytes[..token.end]) };
        let next = start + token.end;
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
            self.index = next;
            return Ok(value);
        }
        let value = if token.is_float {
            Value::from_f64(token.float(text))
        } else if let Some(small) = token.small_int() {
            match Value::int(small) {
                Some(value) => value,
                None => int::from_i64(rt, small)?,
            }
        } else {
            int::from_str_radix(rt, text, 10)?
        };
        self.index = next;
        Ok(value)
    }

    /// The layout window last used at `depth`, or 0.
    #[inline(always)]
    fn hint(&self, depth: usize) -> usize {
        let slot = list::item_at(self.config.keys, HINTS + depth.min(HINT_DEPTHS - 1))
            .expect("a hint slot");
        if slot.is_int() {
            slot.as_int() as usize
        } else {
            0
        }
    }

    /// The key at `self.index` (pointing at its opening `"`) when its bytes match the
    /// `member`th key of the layout at `window`, then consumed; otherwise `None` with
    /// `self.index` unmoved. Every key in an active hint window is resident in `KEY_SLOTS`.
    #[inline]
    fn hinted_key(&mut self, window: usize, member: usize) -> Option<Value> {
        if member >= LAYOUT_KEYS {
            return None;
        }
        let bytes = self.units.narrow_text(self.index + 1)?;
        let key = list::item_at(self.config.keys, window + member)?;
        let text = Gc::<string::Str>::exact(key).filter(|&t| string::json_plain(t))?;
        let units = string::narrow_units(&text)?;
        if bytes.get(units.len()) != Some(&b'"') || !same_bytes(&bytes[..units.len()], units) {
            return None;
        }
        self.index += 1 + units.len() + 1;
        Some(key)
    }

    /// Flushes staged immediate object members onto `self.config.stack` when a hinted object
    /// encounters a non-immediate value, a hint mismatch, or a shorter prefix.
    #[cold]
    #[inline(never)]
    fn spill_staged_object(&self, rt: &mut Rt, window: usize, values: &[Value]) -> PyResult<()> {
        let stack = self.config.stack;
        let cache = self.config.keys;
        for (member, &value) in values.iter().enumerate() {
            let key = list::item_at(cache, window + member).expect("hinted key");
            list::append(rt, stack, key)?;
            list::append(rt, stack, value)?;
        }
        Ok(())
    }

    /// `_parse_object_unicode`: the members after `{` at `self.index`.
    #[inline(always)]
    fn parse_object(&mut self, rt: &mut Rt, depth: usize) -> PyResult<Value> {
        let units = self.units;
        let pairs = !self.config.object_pairs_hook.is_none();
        let hookless = self.config.object_hook.is_none()
            && !pairs
            && self.config.array_hook.is_none()
            && self.config.parse_float.is_none()
            && self.config.parse_int.is_none();
        let stack = self.config.stack;
        let base = list::len(stack);
        let hint = if !pairs { self.hint(depth) } else { 0 };
        let mut hinted = hint != 0;
        let mut staged_vals = [Value::NONE; LAYOUT_KEYS];
        let mut staged = hinted && hookless;
        let saved_callback = self.callback_ran;
        let mut count = 0usize;
        self.index = units.skip_whitespace(self.index);
        if !self.at(self.index, b'}') {
            loop {
                if !self.at(self.index, b'"') {
                    return Err(decode_error(
                        rt,
                        "Expecting property name enclosed in double quotes",
                        self.text,
                        self.index as isize,
                    ));
                }
                let key = if hinted
                    && let Some(key) = self.hinted_key(hint, count)
                {
                    key
                } else {
                    hinted = false;
                    if staged {
                        staged = false;
                        self.spill_staged_object(rt, hint, &staged_vals[..count])?;
                    }
                    self.member_key(rt)?
                };
                self.index = units.skip_whitespace(self.index);
                if !self.at(self.index, b':') {
                    return Err(decode_error(
                        rt,
                        "Expecting ':' delimiter",
                        self.text,
                        self.index as isize,
                    ));
                }
                self.index = units.skip_whitespace(self.index + 1);
                let value = self.scan_once(rt)?;
                if pairs {
                    let item = tuple::from_slice(rt, &[key, value])?;
                    list::append(rt, stack, item)?;
                } else if staged
                    && count < LAYOUT_KEYS
                    && !value.is_heap()
                    && self.callback_ran == saved_callback
                {
                    staged_vals[count] = value;
                } else {
                    if staged {
                        staged = false;
                        self.spill_staged_object(rt, hint, &staged_vals[..count])?;
                    }
                    list::append(rt, stack, key)?;
                    list::append(rt, stack, value)?;
                }
                count += 1;
                self.index = units.skip_whitespace(self.index);
                if self.at(self.index, b'}') {
                    break;
                }
                if !self.at(self.index, b',') {
                    return Err(decode_error(
                        rt,
                        "Expecting ',' delimiter",
                        self.text,
                        self.index as isize,
                    ));
                }
                let comma = self.index;
                self.index = units.skip_whitespace(self.index + 1);
                if self.at(self.index, b'}') {
                    return Err(decode_error(
                        rt,
                        "Illegal trailing comma before end of object",
                        self.text,
                        comma as isize,
                    ));
                }
            }
        }
        self.index += 1;
        if pairs {
            let result = self.pop_list(rt, base)?;
            return rt.call(self.config.object_pairs_hook, &[result]);
        }
        if staged {
            if count == 0 {
                return dict::new(rt);
            }
            let cache = self.config.keys;
            if list::item_at(cache, hint + LAYOUT_KEYS + 1) == Value::int(count as i64) {
                let template = Gc::<dict::FrozenDict>::downcast(
                    list::item_at(cache, hint + LAYOUT_KEYS).expect("layout template"),
                )
                .expect("frozen dict template");
                return dict::from_literal_template(rt, template, &staged_vals[..count]);
            }
            self.spill_staged_object(rt, hint, &staged_vals[..count])?;
        }
        // The members in document order, so a repeated key keeps its first position and
        // its last value.
        let result = if let Some(template) =
            self.layout(rt, base, count, depth, hinted.then_some(hint))?
        {
            let mut values = [Value::NONE; LAYOUT_KEYS];
            for (member, value) in values[..count].iter_mut().enumerate() {
                *value = list::item_at(stack, base + 2 * member + 1).expect("member value");
            }
            // The stack keeps the values alive until it is truncated below.
            dict::from_literal_template(rt, template, &values[..count])?
        } else {
            let object = dict::with_capacity(rt, count)?;
            for member in 0..count {
                let key = list::item_at(stack, base + 2 * member).expect("member key");
                let value = list::item_at(stack, base + 2 * member + 1).expect("member value");
                dict::setitem(rt, object, key, value)?;
            }
            object.value(rt)
        };
        list::truncate(stack, base);
        if !self.config.object_hook.is_none() {
            return rt.call(self.config.object_hook, &[result]);
        }
        Ok(result)
    }

    /// Moves `stack[base..]` plus `next` into a dedicated result list and roots it at
    /// `stack[base]`, so large arrays neither grow the shared scratch stack nor copy at `]`.
    #[cold]
    #[inline(never)]
    fn promote_array(&self, rt: &mut Rt, base: usize, next: Value) -> PyResult<Gc<list::List>> {
        let stack = self.config.stack;
        list::append(rt, stack, next)?;
        let count = list::len(stack) - base;
        let out = list::with_capacity(rt, count * 2)?;
        for offset in 0..count {
            let item = list::item_at(stack, base + offset).expect("stacked array item");
            list::append(rt, out, item)?;
        }
        list::truncate(stack, base);
        list::append(rt, stack, out.value(rt))?;
        Ok(out)
    }

    /// `_parse_array_unicode`: the items after `[` at `self.index`.
    #[inline(always)]
    fn parse_array(&mut self, rt: &mut Rt) -> PyResult<Value> {
        const DIRECT_THRESHOLD: usize = 16;

        let units = self.units;
        let stack = self.config.stack;
        let base = list::len(stack);
        // Short numeric arrays can be materialized directly. Only immediates
        // stay here across scanner calls; all heap references use the traced stack.
        let mut prefix = [Value::NONE; 4];
        let mut staged = Some(0usize);
        let mut direct: Option<Gc<list::List>> = None;
        self.index = units.skip_whitespace(self.index);
        if !self.at(self.index, b']') {
            loop {
                let value = self.scan_once(rt)?;
                if let Some(out) = direct {
                    list::append(rt, out, value)?;
                } else if let Some(n) = staged
                    && n < prefix.len()
                    && !value.is_heap()
                {
                    prefix[n] = value;
                    staged = Some(n + 1);
                } else {
                    if let Some(n) = staged.take()
                        && n != 0
                    {
                        list::extend_from_slice(rt, stack, &prefix[..n])?;
                    }
                    if list::len(stack) - base == DIRECT_THRESHOLD {
                        direct = Some(self.promote_array(rt, base, value)?);
                    } else {
                        list::append(rt, stack, value)?;
                    }
                }
                self.index = units.skip_whitespace(self.index);
                if self.at(self.index, b']') {
                    break;
                }
                if !self.at(self.index, b',') {
                    return Err(decode_error(
                        rt,
                        "Expecting ',' delimiter",
                        self.text,
                        self.index as isize,
                    ));
                }
                let comma = self.index;
                self.index = units.skip_whitespace(self.index + 1);
                if self.at(self.index, b']') {
                    return Err(decode_error(
                        rt,
                        "Illegal trailing comma before end of array",
                        self.text,
                        comma as isize,
                    ));
                }
            }
        }
        self.index += 1;
        let result = if let Some(out) = direct {
            list::truncate(stack, base);
            out.value(rt)
        } else if let Some(n) = staged {
            list::from_slice(rt, &prefix[..n])?
        } else {
            self.pop_list(rt, base)?
        };
        if !self.config.array_hook.is_none() {
            return rt.call(self.config.array_hook, &[result]);
        }
        Ok(result)
    }

    /// The literal template of the object whose `count` members are on the stack from
    /// `base`, so the dict is built at once without hashing a key. The key cache gives one
    /// string per spelling, so key identities name a layout: one of a pair of windows holds
    /// it, the newest layout first. `None` (an ordinary dict) for an empty or larger
    /// object, a repeated key (it keeps its first position and its last value), or a key
    /// the key cache does not hold, whose identity changes from document to document.
    fn layout(
        &self,
        rt: &mut Rt,
        base: usize,
        count: usize,
        depth: usize,
        hinted: Option<usize>,
    ) -> PyResult<Option<Gc<dict::FrozenDict>>> {
        if count == 0 || count > LAYOUT_KEYS {
            return Ok(None);
        }
        let stack = self.config.stack;
        let cache = self.config.keys;
        let mut keys = [Value::NONE; LAYOUT_KEYS];
        for (member, key) in keys[..count].iter_mut().enumerate() {
            *key = list::item_at(stack, base + 2 * member).expect("member key");
        }
        let keys = &keys[..count];
        let held = |at: usize| list::item_at(cache, at).expect("a key cache slot");
        let tally = Value::int(count as i64).expect("a small count");
        let matches_window = |slot: usize| {
            held(slot + LAYOUT_KEYS + 1) == tally
                && keys.iter().enumerate().all(|(i, &key)| held(slot + i) == key)
        };
        if let Some(slot) = hinted
            && matches_window(slot)
        {
            return Ok(Gc::<dict::FrozenDict>::downcast(held(slot + LAYOUT_KEYS)));
        }
        let window = |layout: usize| KEY_SLOTS + layout * (LAYOUT_KEYS + 2);
        let hash = keys.iter().fold(count as u64, |hash, key| {
            (hash ^ key.addr() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        });
        let pair = (hash >> (64 - LAYOUTS.trailing_zeros())) as usize & !1;
        let text = |key: Value| Gc::<string::Str>::exact(key).expect("a str key");
        let resident = |key: Value| {
            string::narrow_units(&text(key)).is_some_and(|body| {
                let slot = key_slot(body);
                body.len() <= KEY_CACHED && (held(slot) == key || held(slot ^ 1) == key)
            })
        };
        let slot = if let Some(slot) = [window(pair), window(pair | 1)]
            .into_iter()
            .find(|&slot| matches_window(slot))
        {
            slot
        } else {
            if !keys.iter().all(|&key| resident(key))
                || keys.iter().enumerate().any(|(i, &key)| {
                    keys[..i]
                        .iter()
                        .any(|&prior| prior == key || string::eq(text(prior), text(key)))
                })
            {
                return Ok(None);
            }
            let template = dict::literal_template(rt, keys.iter().copied())?;
            let (slot, older) = (window(pair), window(pair | 1));
            // SAFETY: `cache` is private and permanently `KEY_CACHE` long.
            unsafe {
                for i in 0..LAYOUT_KEYS + 2 {
                    list::set_item_unchecked(rt, cache, older + i, held(slot + i));
                }
                for (i, &key) in keys.iter().enumerate() {
                    list::set_item_unchecked(rt, cache, slot + i, key);
                }
                list::set_item_unchecked(rt, cache, slot + LAYOUT_KEYS, template);
                list::set_item_unchecked(rt, cache, slot + LAYOUT_KEYS + 1, tally);
            }
            slot
        };
        let hint_slot = HINTS + depth.min(HINT_DEPTHS - 1);
        let slot_val = Value::int(slot as i64).expect("a small slot");
        if held(hint_slot) != slot_val && keys.iter().all(|&key| resident(key)) {
            // SAFETY: `cache` is private and permanently `KEY_CACHE` long.
            unsafe { list::set_item_unchecked(rt, cache, hint_slot, slot_val) };
        }
        Ok(Gc::<dict::FrozenDict>::downcast(held(slot + LAYOUT_KEYS)))
    }

    /// The key whose opening quote is at `self.index`: from the key cache when it holds the
    /// key, else decoded, memoized and cached.
    #[inline]
    fn member_key(&mut self, rt: &mut Rt) -> PyResult<Value> {
        let start = self.index + 1;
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
            Gc::<string::Str>::exact(cached).is_some_and(|text| {
                string::narrow_units(&text).is_some_and(|units| same_bytes(units, body))
            })
        };
        for slot in [slot, slot ^ 1] {
            let cached = held(slot);
            if is_key(cached) {
                self.index = start + body.len() + 1;
                return Ok(cached);
            }
        }
        let end = start + body.len();
        let key = if self.ascii {
            // SAFETY: `self.object` is pure ASCII and stays rooted for this call.
            unsafe { string::from_ascii_unchecked(rt, body)? }
        } else {
            string::substring(rt, self.object, start, end)?
        };
        let key = self.memoize(rt, key)?;
        self.index = end + 1;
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
            // Invalidate layout hints so `hinted_key` only ever returns keys resident in `KEY_SLOTS`.
            for h in HINTS..KEY_CACHE {
                // SAFETY: `keys` is private and permanently `KEY_CACHE` long.
                unsafe { list::set_item_unchecked(rt, keys, h, Value::NONE) };
            }
        }
        // SAFETY: `keys` is private and permanently `KEY_CACHE` long; `slot < KEY_SLOTS`.
        unsafe { list::set_item_unchecked(rt, keys, slot, key) };
        Ok(key)
    }

    /// The key whose body starts at `start`, through the memo.
    #[cold]
    #[inline(never)]
    fn memo_key(&mut self, rt: &mut Rt, start: usize) -> PyResult<Value> {
        let strict = self.config.strict;
        let (key, next) = scan_string(
            rt,
            self.units,
            self.object,
            self.text,
            start as isize,
            strict,
        )?;
        let key = self.memoize(rt, key)?;
        self.index = next;
        Ok(key)
    }

    /// `memo.setdefault(key, key)`: equal keys of one document are one object, as in
    /// `CPython`.
    fn memoize(&mut self, rt: &mut Rt, key: Value) -> PyResult<Value> {
        let memo = if let Some(memo) = self.memo {
            memo
        } else {
            let memo = Gc::<dict::Dict>::downcast(dict::new(rt)?).expect("new dict");
            self.memo = Some(memo);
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
        let keys = list::from_slice(rt, &[Value::NONE; KEY_CACHE])?;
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
    let ascii = string::is_ascii(string_object);
    let result = match string::narrow_units(&string_object) {
        Some(bytes) => scan_units(rt, Narrow(bytes), string_object, ascii, text, config, index),
        None => scan_units(rt, Wide(string_object), string_object, false, text, config, index),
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
    ascii: bool,
    text: Value,
    config: Config,
    index: usize,
) -> PyResult<(Value, usize)> {
    let mut scan = Scan {
        units,
        index,
        object,
        ascii,
        text,
        config,
        depth: 0,
        callback_ran: false,
        memo: None,
        marker: core::marker::PhantomData,
    };
    let value = scan.scan_once(rt)?;
    Ok((value, scan.index))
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
    decode_document(rt, scanner, text, string_object)
}

/// [`decode`] for a compiled trace, which must not run Python code: only for a scanner
/// without hooks or custom number parsers, and an error (whose `JSONDecodeError` would run
/// Python) declines after nothing observable, leaving the interpreter's call to raise it.
pub(super) fn trace_decode(
    rt: &mut Rt,
    _: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    let &[decoder, text, raw_decode] = args else {
        return None;
    };
    if !names.is_none() {
        return None;
    }
    let string_object = Gc::<string::Str>::downcast(text)?;
    let scanner = match plain_scanner(rt, decoder, raw_decode) {
        Ok(scanner) => scanner?,
        Err(raised) => return Some(Err(raised)),
    };
    let float = rt.ty(BuiltinType::Float).value(rt);
    let int = rt.ty(BuiltinType::Int).value(rt);
    let hookless = [OBJECT_HOOK, OBJECT_PAIRS_HOOK, ARRAY_HOOK]
        .into_iter()
        .all(|index| field(rt, scanner, index).is_none())
        && field(rt, scanner, PARSE_FLOAT) == float
        && field(rt, scanner, PARSE_INT) == int;
    if !hookless {
        return None;
    }
    match super::tracing_decode(|| decode_document(rt, scanner, text, string_object)) {
        Ok(value) => Some(Ok(value)),
        Err(_) => {
            rt.clear_exception();
            None
        }
    }
}

/// The document `text` (`string_object`) between optional whitespace, by `scanner`, with
/// `decode`'s errors.
fn decode_document(
    rt: &mut Rt,
    scanner: Value,
    text: Value,
    string_object: Gc<string::Str>,
) -> PyResult<Value> {
    let start = skip_whitespace(string_object, 0);
    let (value, next) = match scan_at(rt, scanner, text, string_object, start) {
        Ok(found) => found,
        Err(_) if !super::traced_decode() && rt.pending_matches(Exc::StopIteration) => {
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
