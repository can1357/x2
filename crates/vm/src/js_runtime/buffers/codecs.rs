//! Native byte codecs for the self-hosted `Buffer`, `TextEncoder`, `TextDecoder`, `atob` and
//! `btoa`, working directly on the storage of JS buffer objects and Python exporters.
//!
//! Sources (`src`, `a`, `b`, `hay`, `needle`, `pattern`) are any `ArrayBuffer`, typed array
//! or `DataView` (their live bytes, lent without a copy) or any C-contiguous Python buffer
//! exporter (pinned for the call, also without a copy). Destinations (`dst`) are JS buffer
//! objects. Optional `start`/`end` arguments are byte offsets clamped into the source.
//! Numeric arguments are converted before any storage is touched, and no guest code runs
//! while it is, so a lent span can neither move nor be freed during a call.
//!
//! | Function | Result |
//! |---|---|
//! | `encodeUtf8(str)` | `Uint8Array` (WHATWG: lone surrogates → U+FFFD) |
//! | `encodeUtf8Into(str, dst, offset?)` | `[read UTF-16 units, written bytes]` (whole characters only) |
//! | `decodeUtf8(src, start?, end?, fatal?, stripBOM?)` | string (maximal-subpart U+FFFD replacement, or `TypeError` when `fatal`) |
//! | `utf8CompleteLength(src, start?, end?)` | bytes before a trailing incomplete sequence (streaming decode) |
//! | `utf8ByteLength(str)` | UTF-8 byte length |
//! | `encodeLatin1(str)` / `decodeLatin1(src, …)` | ISO-8859-1 (Node `latin1`/`binary`; encoding keeps the low byte) |
//! | `decodeAscii(src, …)` | Node `ascii` (high bit cleared) |
//! | `decodeWindows1252(src, …)` | WHATWG `windows-1252` (the `latin1`/`ascii` labels of `TextDecoder`) |
//! | `encodeUtf16le(str)` / `decodeUtf16le(src, start?, end?, replaceLone?)` / `decodeUtf16be(…)` | UTF-16; an odd trailing byte is ignored |
//! | `encodeBase64(src, start?, end?, url?)` | base64 (padded) or base64url (unpadded) |
//! | `decodeBase64(str)` | `Uint8Array`, Node's lenient decoder (both alphabets, junk skipped, stops at `=`) |
//! | `decodeBase64Strict(str)` | `Uint8Array`, or `null` when invalid (WHATWG forgiving-base64, for `atob`) |
//! | `encodeHex(src, start?, end?)` / `decodeHex(str)` | lowercase hex; decoding stops at the first invalid pair |
//! | `compare(a, b)` | `-1`, `0` or `1` (bytewise) |
//! | `indexOf(hay, needle, from?)` / `lastIndexOf(hay, needle, from?)` | byte offset or `-1` |
//! | `fillPattern(dst, pattern, start?, end?)` | `dst`, with `pattern` repeated over the range (aliasing allowed) |
//! | `copyBytes(dst, dstStart, src, srcStart?, srcEnd?)` | bytes copied (truncated to fit; overlap allowed) |

use core::cmp::Ordering;
use core::fmt::Write as _;
use core::ptr;
use core::slice;
use std::rc::Rc;

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, buffer, list, native};

use super::element::{ElemKind, to_index, to_integer_or_infinity};
use super::{BackingCell, JsTypedArray, ViewCore, ViewPlan, array_buffer_from_vec, js_bytes, kind_class};
use crate::js_runtime::ops_helpers::js_truthy;
use crate::js_runtime::{add_natives, arg, from_utf16, int_value, type_error};

/// A native codec function (receiver `None`).
const fn function(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

static FUNCTIONS: &[MethodDef] = &[
    function("encodeUtf8", encode_utf8),
    function("encodeUtf8Into", encode_utf8_into),
    function("decodeUtf8", decode_utf8),
    function("utf8CompleteLength", utf8_complete_length),
    function("utf8ByteLength", utf8_byte_length),
    function("encodeLatin1", encode_latin1),
    function("decodeLatin1", decode_latin1),
    function("decodeAscii", decode_ascii),
    function("decodeWindows1252", decode_windows1252),
    function("encodeUtf16le", encode_utf16le),
    function("decodeUtf16le", decode_utf16le),
    function("decodeUtf16be", decode_utf16be),
    function("encodeBase64", encode_base64),
    function("decodeBase64", decode_base64),
    function("decodeBase64Strict", decode_base64_strict),
    function("encodeHex", encode_hex),
    function("decodeHex", decode_hex),
    function("compare", compare),
    function("indexOf", index_of),
    function("lastIndexOf", last_index_of),
    function("fillPattern", fill_pattern),
    function("copyBytes", copy_bytes),
];

/// A fresh dict of the codec functions.
pub(super) fn natives(rt: &mut Rt) -> PyResult<Value> {
    let value = dict::new(rt)?;
    let target = Gc::<Dict>::exact(value).expect("fresh dict");
    add_natives(rt, target, FUNCTIONS)?;
    Ok(value)
}

// ---------------------------------------------------------------------------------------
// Sources, destinations and results.
// ---------------------------------------------------------------------------------------

/// Lends the bytes of `value` as a raw span: the live bytes of a JS buffer object (its cell
/// kept alive meanwhile) or a pinned C-contiguous Python export. `body` runs no guest code.
fn with_source_raw<R>(rt: &mut Rt, value: Value, body: impl FnOnce(&mut Rt, *const u8, usize) -> PyResult<R>) -> PyResult<R> {
    match js_bytes(&value) {
        Some(Some((cell, data, length, _))) => {
            let result = body(rt, data, length);
            drop(cell);
            result
        }
        Some(None) => Err(type_error(rt, "Cannot read from a detached ArrayBuffer")),
        None => buffer::with_contiguous_export(rt, value, |rt, span| body(rt, span.cast::<u8>(), span.len())),
    }
}

/// [`with_source_raw`] as a slice, for bodies that only read and allocate.
fn with_source<R>(rt: &mut Rt, value: Value, body: impl FnOnce(&mut Rt, &[u8]) -> PyResult<R>) -> PyResult<R> {
    with_source_raw(rt, value, |rt, data, length| {
        // SAFETY: the span is live and pinned for the body, which runs no guest code and
        // writes no buffer storage, so nothing mutates, moves or frees it meanwhile.
        body(rt, unsafe { slice::from_raw_parts(data, length) })
    })
}

/// The live, writable span of a JS buffer object, looked up after every conversion; it is
/// written only through raw pointers before the call returns.
fn target(rt: &mut Rt, value: Value) -> PyResult<(Rc<BackingCell>, *mut u8, usize)> {
    match js_bytes(&value) {
        Some(Some((cell, data, length, true))) => Ok((cell, data, length)),
        Some(Some(_)) => Err(type_error(rt, "Cannot write into a read-only buffer")),
        Some(None) => Err(type_error(rt, "Cannot write into a detached ArrayBuffer")),
        None => Err(type_error(rt, "The target must be an ArrayBuffer, a typed array or a DataView")),
    }
}

/// A `Uint8Array` that takes over `bytes`' allocation.
fn uint8_from_vec(rt: &mut Rt, bytes: Vec<u8>) -> PyResult<Value> {
    let length = bytes.len();
    let (buffer, cell) = array_buffer_from_vec(rt, bytes)?;
    let class = kind_class(rt, ElemKind::U8)?;
    let plan = ViewPlan { buffer, cell, byte_offset: 0, length: Some(length), readonly: false };
    native::alloc(rt, class, JsTypedArray::with_core(ViewCore::new(ElemKind::U8 as u8, 0, plan)))
}

/// A string argument.
fn text_arg(rt: &mut Rt, args: &[Value], index: usize) -> PyResult<Gc<Str>> {
    Gc::<Str>::downcast(arg(args, index)).ok_or_else(|| type_error(rt, "The argument must be of type string"))
}

/// Optional `start`/`end` byte offsets, converted before any storage is lent.
#[derive(Clone, Copy)]
struct Range {
    start: f64,
    end: f64,
}

impl Range {
    fn of(rt: &mut Rt, start: Value, end: Value) -> PyResult<Self> {
        let start = if start.is_undefined() { 0.0 } else { to_integer_or_infinity(rt, start)? };
        let end = if end.is_undefined() { f64::INFINITY } else { to_integer_or_infinity(rt, end)? };
        Ok(Self { start, end })
    }

    /// `start..end` clamped into `0..=length` (`end` not before `start`).
    fn clamp(self, length: usize) -> (usize, usize) {
        let bound = |offset: f64| if offset <= 0.0 { 0 } else { offset.min(length as f64) as usize };
        let start = bound(self.start);
        (start, bound(self.end).max(start))
    }
}

/// The scalars of a JS string with their UTF-16 lengths: surrogate code points stored as a
/// pair join into one scalar, lone surrogates become U+FFFD (WHATWG UTF-8 encode).
fn scalars(text: Gc<Str>) -> impl Iterator<Item = (char, usize)> {
    let mut points = string::code_points(text).peekable();
    core::iter::from_fn(move || {
        let point = points.next()?;
        if (0xD800..0xDC00).contains(&point)
            && let Some(&low) = points.peek()
            && (0xDC00..0xE000).contains(&low)
        {
            points.next();
            let scalar = 0x1_0000 + ((point - 0xD800) << 10) + (low - 0xDC00);
            return Some((char::from_u32(scalar).unwrap_or('\u{FFFD}'), 2));
        }
        Some(match char::from_u32(point) {
            Some(scalar) => (scalar, if point > 0xFFFF { 2 } else { 1 }),
            None => ('\u{FFFD}', 1),
        })
    })
}

/// The UTF-8 encoding of a JS string.
fn utf8_of(rt: &mut Rt, text: Gc<Str>) -> PyResult<Vec<u8>> {
    let mut out = Vec::new();
    match string::utf8_into(text, &mut out) {
        Some(Ok(())) => Ok(out),
        Some(Err(_)) => Err(rt.raise(Exc::MemoryError, ErrArg::Empty)),
        None => {
            out.clear();
            for (scalar, _) in scalars(text) {
                out.extend_from_slice(scalar.encode_utf8(&mut [0; 4]).as_bytes());
            }
            Ok(out)
        }
    }
}

// ---------------------------------------------------------------------------------------
// UTF-8.
// ---------------------------------------------------------------------------------------

fn encode_utf8(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_arg(rt, args, 0)?;
    let bytes = utf8_of(rt, text)?;
    uint8_from_vec(rt, bytes)
}

fn encode_utf8_into(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_arg(rt, args, 0)?;
    let offset = to_index(rt, arg(args, 2), "offset")?;
    let (cell, data, length) = target(rt, arg(args, 1))?;
    let start = offset.min(length);
    let (mut written, mut read) = (start, 0_usize);
    for (scalar, units) in scalars(text) {
        let mut scratch = [0; 4];
        let encoded = scalar.encode_utf8(&mut scratch).as_bytes();
        if written + encoded.len() > length {
            break;
        }
        // SAFETY: `written + encoded.len() <= length` inside the live, writable span.
        unsafe { ptr::copy_nonoverlapping(encoded.as_ptr(), data.add(written), encoded.len()) };
        written += encoded.len();
        read += units;
    }
    drop(cell);
    let counts = [int_value(read as i64), int_value((written - start) as i64)];
    list::from_slice(rt, &counts)
}

/// A string from UTF-8 bytes: one validating copy when valid, else maximal-subpart
/// replacement (or `TypeError` when `fatal`).
fn utf8_text(rt: &mut Rt, bytes: &[u8], fatal: bool) -> PyResult<Value> {
    if let Some((text, _)) = string::decode_utf8(rt, bytes, false)? {
        return Ok(text);
    }
    if fatal {
        return Err(type_error(rt, "The encoded data was not valid for encoding utf-8"));
    }
    let text = String::from_utf8_lossy(bytes);
    string::from_str(rt, &text)
}

fn decode_utf8(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let range = Range::of(rt, arg(args, 1), arg(args, 2))?;
    let fatal = js_truthy(arg(args, 3));
    let strip_bom = js_truthy(arg(args, 4));
    with_source(rt, arg(args, 0), |rt, bytes| {
        let (start, end) = range.clamp(bytes.len());
        let mut bytes = &bytes[start..end];
        if strip_bom && bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
            bytes = &bytes[3..];
        }
        utf8_text(rt, bytes, fatal)
    })
}

/// The length of the prefix of `bytes` that ends on a character boundary, leaving out a
/// trailing sequence cut short (invalid bytes count as complete: they decode to U+FFFD).
pub(super) fn complete_prefix(bytes: &[u8]) -> usize {
    let length = bytes.len();
    for back in 1..=length.min(3) {
        let byte = bytes[length - back];
        if byte & 0xC0 == 0x80 {
            continue;
        }
        let needed = match byte {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => 1,
        };
        return if needed > back { length - back } else { length };
    }
    length
}

fn utf8_complete_length(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let range = Range::of(rt, arg(args, 1), arg(args, 2))?;
    with_source(rt, arg(args, 0), |_, bytes| {
        let (start, end) = range.clamp(bytes.len());
        Ok(int_value(complete_prefix(&bytes[start..end]) as i64))
    })
}

fn utf8_byte_length(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_arg(rt, args, 0)?;
    let length = if string::is_ascii(text) {
        string::len(text)
    } else {
        scalars(text).map(|(scalar, _)| scalar.len_utf8()).sum()
    };
    Ok(int_value(length as i64))
}

// ---------------------------------------------------------------------------------------
// Single-byte encodings.
// ---------------------------------------------------------------------------------------

fn encode_latin1(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_arg(rt, args, 0)?;
    let bytes = match string::narrow_units(&text) {
        Some(units) => units.to_vec(),
        None => string::code_points(text).map(|point| point as u8).collect(),
    };
    uint8_from_vec(rt, bytes)
}

fn decode_latin1(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let range = Range::of(rt, arg(args, 1), arg(args, 2))?;
    with_source(rt, arg(args, 0), |rt, bytes| {
        let (start, end) = range.clamp(bytes.len());
        string::from_latin1(rt, &bytes[start..end])
    })
}

fn decode_ascii(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let range = Range::of(rt, arg(args, 1), arg(args, 2))?;
    with_source(rt, arg(args, 0), |rt, bytes| {
        let (start, end) = range.clamp(bytes.len());
        let bytes = &bytes[start..end];
        if bytes.is_ascii() {
            return string::from_latin1(rt, bytes);
        }
        let masked: Vec<u8> = bytes.iter().map(|&byte| byte & 0x7F).collect();
        string::from_latin1(rt, &masked)
    })
}

/// windows-1252 code points of bytes `0x80..=0x9F` (the rest equal their byte).
const WINDOWS_1252: [u32; 32] = [
    0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x8D, 0x017D,
    0x8F, 0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x9D,
    0x017E, 0x0178,
];

fn decode_windows1252(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let range = Range::of(rt, arg(args, 1), arg(args, 2))?;
    with_source(rt, arg(args, 0), |rt, bytes| {
        let (start, end) = range.clamp(bytes.len());
        let bytes = &bytes[start..end];
        if !bytes.iter().any(|byte| (0x80..=0x9F).contains(byte)) {
            return string::from_latin1(rt, bytes);
        }
        let points: Vec<u32> = bytes
            .iter()
            .map(|&byte| if (0x80..=0x9F).contains(&byte) { WINDOWS_1252[usize::from(byte - 0x80)] } else { u32::from(byte) })
            .collect();
        string::from_code_points(rt, &points)
    })
}

// ---------------------------------------------------------------------------------------
// UTF-16.
// ---------------------------------------------------------------------------------------

fn encode_utf16le(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_arg(rt, args, 0)?;
    let mut bytes = Vec::with_capacity(string::len(text) * 2);
    for point in string::code_points(text) {
        if point > 0xFFFF {
            let offset = point - 0x1_0000;
            bytes.extend_from_slice(&((0xD800 + (offset >> 10)) as u16).to_le_bytes());
            bytes.extend_from_slice(&((0xDC00 + (offset & 0x3FF)) as u16).to_le_bytes());
        } else {
            bytes.extend_from_slice(&(point as u16).to_le_bytes());
        }
    }
    uint8_from_vec(rt, bytes)
}

/// A string from UTF-16 bytes; unpaired surrogates become U+FFFD when `replace_lone`.
fn decode_utf16(rt: &mut Rt, args: &[Value], little: bool) -> PyResult<Value> {
    let range = Range::of(rt, arg(args, 1), arg(args, 2))?;
    let replace_lone = js_truthy(arg(args, 3));
    with_source(rt, arg(args, 0), |rt, bytes| {
        let (start, end) = range.clamp(bytes.len());
        let mut units: Vec<u16> = bytes[start..end]
            .chunks_exact(2)
            .map(|pair| if little { u16::from_le_bytes([pair[0], pair[1]]) } else { u16::from_be_bytes([pair[0], pair[1]]) })
            .collect();
        if replace_lone {
            let mut index = 0;
            while index < units.len() {
                let unit = units[index];
                if (0xD800..0xDC00).contains(&unit) && units.get(index + 1).is_some_and(|low| (0xDC00..0xE000).contains(low)) {
                    index += 2;
                    continue;
                }
                if (0xD800..0xE000).contains(&unit) {
                    units[index] = 0xFFFD;
                }
                index += 1;
            }
        }
        from_utf16(rt, &units)
    })
}

fn decode_utf16le(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    decode_utf16(rt, args, true)
}

fn decode_utf16be(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    decode_utf16(rt, args, false)
}

// ---------------------------------------------------------------------------------------
// Base64 and hex.
// ---------------------------------------------------------------------------------------

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const BASE64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Base64 of `bytes`: padded standard, or unpadded URL-safe.
pub(in crate::js_runtime) fn base64_encode(bytes: &[u8], url: bool) -> String {
    let alphabet = if url { BASE64_URL } else { BASE64 };
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = (u32::from(chunk[0]) << 16)
            | (u32::from(chunk.get(1).copied().unwrap_or(0)) << 8)
            | u32::from(chunk.get(2).copied().unwrap_or(0));
        let digits = chunk.len() + 1;
        for position in 0..4 {
            if position < digits {
                out.push(char::from(alphabet[((group >> (18 - 6 * position)) & 63) as usize]));
            } else if !url {
                out.push('=');
            }
        }
    }
    out
}

/// The 6-bit value of a base64 digit of either alphabet.
fn sextet(point: u32, url_too: bool) -> Option<u32> {
    let c = char::from_u32(point)?;
    Some(match c {
        'A'..='Z' => point - u32::from(b'A'),
        'a'..='z' => point - u32::from(b'a') + 26,
        '0'..='9' => point - u32::from(b'0') + 52,
        '+' => 62,
        '/' => 63,
        '-' if url_too => 62,
        '_' if url_too => 63,
        _ => return None,
    })
}

/// Appends the bytes of base64 digits; leftover bits of a partial group are dropped.
struct Sextets {
    out: Vec<u8>,
    accumulator: u32,
    bits: u32,
}

impl Sextets {
    fn new(capacity: usize) -> Self {
        Self { out: Vec::with_capacity(capacity), accumulator: 0, bits: 0 }
    }

    fn push(&mut self, value: u32) {
        self.accumulator = (self.accumulator << 6) | value;
        self.bits += 6;
        if self.bits >= 8 {
            self.bits -= 8;
            self.out.push((self.accumulator >> self.bits) as u8);
            self.accumulator &= (1 << self.bits) - 1;
        }
    }
}

fn encode_base64(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let range = Range::of(rt, arg(args, 1), arg(args, 2))?;
    let url = js_truthy(arg(args, 3));
    with_source(rt, arg(args, 0), |rt, bytes| {
        let (start, end) = range.clamp(bytes.len());
        let text = base64_encode(&bytes[start..end], url);
        string::from_latin1(rt, text.as_bytes())
    })
}

/// Node's lenient decoder: both alphabets, other characters skipped, `=` ends the data.
fn decode_base64(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_arg(rt, args, 0)?;
    let mut sextets = Sextets::new(string::len(text) / 4 * 3 + 3);
    for point in string::code_points(text) {
        if point == u32::from(b'=') {
            break;
        }
        if let Some(value) = sextet(point, true) {
            sextets.push(value);
        }
    }
    uint8_from_vec(rt, sextets.out)
}

/// WHATWG forgiving-base64 decode (`atob`): `null` when the input is invalid.
fn decode_base64_strict(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_arg(rt, args, 0)?;
    match forgiving_base64_decode(text) {
        Some(bytes) => uint8_from_vec(rt, bytes),
        None => Ok(Value::NONE),
    }
}

/// WHATWG forgiving-base64 decode: ASCII whitespace is skipped, up to two `=` may end a
/// length divisible by 4, and leftover bits of a partial group are dropped; `None` when
/// the input is invalid.
pub(in crate::js_runtime) fn forgiving_base64_decode(text: Gc<Str>) -> Option<Vec<u8>> {
    let mut digits: Vec<u32> = string::code_points(text)
        .filter(|&point| !matches!(point, 0x09 | 0x0A | 0x0C | 0x0D | 0x20))
        .collect();
    if digits.len() % 4 == 0 {
        let padding = digits.iter().rev().take(2).take_while(|&&point| point == u32::from(b'=')).count();
        digits.truncate(digits.len() - padding);
    }
    if digits.len() % 4 == 1 {
        return None;
    }
    let mut sextets = Sextets::new(digits.len() / 4 * 3 + 3);
    for point in digits {
        sextets.push(sextet(point, false)?);
    }
    Some(sextets.out)
}

fn encode_hex(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let range = Range::of(rt, arg(args, 1), arg(args, 2))?;
    with_source(rt, arg(args, 0), |rt, bytes| {
        let (start, end) = range.clamp(bytes.len());
        let mut text = String::with_capacity((end - start) * 2);
        for byte in &bytes[start..end] {
            let _ = write!(text, "{byte:02x}");
        }
        string::from_latin1(rt, text.as_bytes())
    })
}

/// Node's hex decoder: pairs of hex digits until the first invalid pair.
fn decode_hex(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_arg(rt, args, 0)?;
    let digit = |point: u32| char::from_u32(point).and_then(|c| c.to_digit(16));
    let mut out = Vec::with_capacity(string::len(text) / 2);
    let mut points = string::code_points(text);
    while let (Some(high), Some(low)) = (points.next(), points.next()) {
        let (Some(high), Some(low)) = (digit(high), digit(low)) else {
            break;
        };
        out.push(((high << 4) | low) as u8);
    }
    uint8_from_vec(rt, out)
}

// ---------------------------------------------------------------------------------------
// Comparison, search, fill and copy.
// ---------------------------------------------------------------------------------------

fn compare(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let right = arg(args, 1);
    with_source(rt, arg(args, 0), |rt, left| {
        with_source(rt, right, |_, right| {
            Ok(int_value(match left.cmp(right) {
                Ordering::Less => -1,
                Ordering::Equal => 0,
                Ordering::Greater => 1,
            }))
        })
    })
}

/// The `from` argument of a search (`None` when absent).
fn search_from(rt: &mut Rt, value: Value) -> PyResult<Option<f64>> {
    if value.is_undefined() { Ok(None) } else { to_integer_or_infinity(rt, value).map(Some) }
}

fn index_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let needle = arg(args, 1);
    let from = search_from(rt, arg(args, 2))?.unwrap_or(0.0);
    with_source(rt, arg(args, 0), |rt, hay| {
        with_source(rt, needle, |_, needle| {
            let length = hay.len();
            let start = if from < 0.0 { (length as f64 + from).max(0.0) as usize } else { from.min(length as f64) as usize };
            if needle.is_empty() {
                return Ok(int_value(start as i64));
            }
            let found = xutf::find::<xutf::Utf8>(&hay[start..], needle);
            Ok(int_value(found.map_or(-1, |offset| (start + offset) as i64)))
        })
    })
}

fn last_index_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let needle = arg(args, 1);
    let from = search_from(rt, arg(args, 2))?;
    with_source(rt, arg(args, 0), |rt, hay| {
        with_source(rt, needle, |_, needle| {
            let length = hay.len();
            let last = match from {
                None => length as f64,
                Some(from) if from < 0.0 => length as f64 + from,
                Some(from) => from.min(length as f64),
            };
            if last < 0.0 {
                return Ok(int_value(-1));
            }
            let last = last as usize;
            if needle.is_empty() {
                return Ok(int_value(last.min(length) as i64));
            }
            let end = last.saturating_add(needle.len()).min(length);
            let found = xutf::rfind::<xutf::Utf8>(&hay[..end], needle);
            Ok(int_value(found.map_or(-1, |offset| offset as i64)))
        })
    })
}

fn fill_pattern(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let destination = arg(args, 0);
    let range = Range::of(rt, arg(args, 2), arg(args, 3))?;
    with_source_raw(rt, arg(args, 1), |rt, pattern, pattern_length| {
        let (cell, data, length) = target(rt, destination)?;
        let (start, end) = range.clamp(length);
        if pattern_length == 0 || start >= end {
            return Ok(());
        }
        let region = end - start;
        let first = pattern_length.min(region);
        // SAFETY: `start..end` lies inside the live, writable span; the pattern span is
        // live; `copy` allows the pattern to alias the destination. Later chunks copy from
        // the filled prefix to the disjoint unfilled rest, which preserves the phase.
        unsafe {
            let out = data.add(start);
            ptr::copy(pattern, out, first);
            let mut filled = first;
            while filled < region {
                let chunk = filled.min(region - filled);
                ptr::copy_nonoverlapping(out, out.add(filled), chunk);
                filled += chunk;
            }
        }
        drop(cell);
        Ok(())
    })?;
    Ok(destination)
}

fn copy_bytes(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let destination = arg(args, 0);
    let target_start = search_from(rt, arg(args, 1))?.unwrap_or(0.0);
    let range = Range::of(rt, arg(args, 3), arg(args, 4))?;
    with_source_raw(rt, arg(args, 2), |rt, source, source_length| {
        let (cell, data, length) = target(rt, destination)?;
        let (from, to) = range.clamp(source_length);
        let at = if target_start <= 0.0 { 0 } else { target_start.min(length as f64) as usize };
        let count = (to - from).min(length - at);
        // SAFETY: both ranges lie inside live spans (the destination writable); `copy`
        // allows them to overlap.
        unsafe { ptr::copy(source.add(from), data.add(at), count) };
        drop(cell);
        Ok(int_value(count as i64))
    })
}
