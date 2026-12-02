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
//! | `indexOfLine(buffer, offset?)` | `Bun.indexOfLine`: the byte offset of the first `\n` at or after `offset`, or `-1` (JS buffers only) |
//! | `fillPattern(dst, pattern, start?, end?)` | `dst`, with `pattern` repeated over the range (aliasing allowed) |
//! | `copyBytes(dst, dstStart, src, srcStart?, srcEnd?)` | bytes copied (truncated to fit; overlap allowed) |

use core::cmp::Ordering;
use core::ptr;
use core::slice;
use std::rc::Rc;

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, buffer, list, native};

use super::element::{ElemKind, to_index, to_integer_or_infinity};
use super::{
    BackingCell, JsTypedArray, ViewCore, ViewPlan, array_buffer_from_vec, js_bytes, kind_class,
    typed_array,
};
use crate::js_runtime::js_error::invalid_arguments;
use crate::js_runtime::ops_helpers::{get_prop, is_primitive, js_truthy};
use crate::js_runtime::{
    add_natives, arg, from_utf16, int_value, name, put, rust_text, syntax_error, type_error,
};

/// A native codec function (receiver `None`).
const fn function(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

static FUNCTIONS: &[MethodDef] = &[
    function("encodeUtf8", encode_utf8),
    function("encodeUtf8Buffer", encode_utf8_buffer),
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
    function("indexOfLine", index_of_line).as_intrinsic(objects::Intrinsic::IndexOfLine).with_js_length(1),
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
pub(crate) fn with_source<R>(rt: &mut Rt, value: Value, body: impl FnOnce(&mut Rt, &[u8]) -> PyResult<R>) -> PyResult<R> {
    with_source_raw(rt, value, |rt, data, length| {
        // SAFETY: the span is live and pinned for the body, which runs no guest code and
        // writes no buffer storage, so nothing mutates, moves or frees it meanwhile.
        body(rt, unsafe { slice::from_raw_parts(data, length) })
    })
}

/// Lends immutable bytes to native work without borrowing mutable external/shared storage.
///
/// # Errors
/// A `TypeError` for a non-byte source, or allocation/encoding errors.
pub fn with_stable_byte_source<R>(
    rt: &mut Rt,
    source: Value,
    run: impl FnOnce(&[u8]) -> R,
) -> PyResult<R> {
    if let Some(Some((cell, data, len, _))) = js_bytes(&source)
        && cell.can_compare()
    {
        // SAFETY: private, unexported storage kept alive by `cell`. `run` cannot access
        // the interpreter, which remains borrowed.
        return Ok(run(unsafe { slice::from_raw_parts(data, len) }));
    }
    let bytes = owned_byte_source(rt, source)?;
    Ok(run(&bytes))
}

/// Takes an owned snapshot of a JS byte source for native work on another thread. Strings
/// become UTF-8; detached or out-of-bounds buffers are empty.
///
/// # Errors
/// A `TypeError` for a non-byte source, or allocation/encoding errors.
pub fn owned_byte_source(rt: &mut Rt, source: Value) -> PyResult<Vec<u8>> {
    if let Some(text) = Gc::<Str>::downcast(source) {
        return utf8_of(rt, text);
    }
    let Some(bytes) = js_bytes(&source) else {
        return Err(type_error(rt, "The source must be a string, ArrayBuffer or ArrayBufferView"));
    };
    let Some((cell, data, len, _)) = bytes else { return Ok(Vec::new()) };
    let mut result = Vec::new();
    result.try_reserve_exact(len).map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    if cell.can_compare() {
        // SAFETY: `cell` keeps the private, unexported span live for the copy.
        result.extend_from_slice(unsafe { slice::from_raw_parts(data, len) });
    } else {
        use core::sync::atomic::{AtomicU8, Ordering};
        for offset in 0..len {
            // SAFETY: `cell` keeps every byte of the span live and u8 has byte alignment.
            result.push(unsafe { AtomicU8::from_ptr(data.add(offset)) }.load(Ordering::Relaxed));
        }
    }
    Ok(result)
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

/// The live, writable bytes of a JS buffer object, lent to `body`, which runs no guest code
/// and does not allocate (a system call reading into it).
///
/// # Errors
/// A `TypeError` for read-only, detached or non-buffer values.
pub(crate) fn with_target<R>(rt: &mut Rt, value: Value, body: impl FnOnce(&mut [u8]) -> R) -> PyResult<R> {
    let (cell, data, length) = target(rt, value)?;
    // SAFETY: the span is live and writable; `cell` keeps the storage alive and nothing else
    // touches it while `body`, which runs no guest code, holds it.
    let result = body(unsafe { slice::from_raw_parts_mut(data, length) });
    drop(cell);
    Ok(result)
}

/// A `Uint8Array` that takes over `bytes`' allocation.
pub fn uint8_from_vec(rt: &mut Rt, bytes: Vec<u8>) -> PyResult<Value> {
    let class = kind_class(rt, ElemKind::U8)?;
    uint8_of_class(rt, class, bytes)
}

fn uint8_of_class(rt: &mut Rt, class: Gc<objects::typeobj::Type>, bytes: Vec<u8>) -> PyResult<Value> {
    let length = bytes.len();
    let (buffer, cell) = array_buffer_from_vec(rt, bytes)?;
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
pub(in crate::js_runtime) fn utf8_of(rt: &mut Rt, text: Gc<Str>) -> PyResult<Vec<u8>> {
    let mut out = Vec::new();
    match string::utf8_lossy_into(text, &mut out) {
        Ok(()) => Ok(out),
        Err(_) => Err(rt.raise(Exc::MemoryError, ErrArg::Empty)),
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

fn encode_utf8_buffer(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_arg(rt, args, 0)?;
    let ctor = arg(args, 1);
    let bytes = utf8_of(rt, text)?;
    if let Some(class) = super::type_rt(rt, &super::NODE_BUFFER)
        && ctor == class.value(rt)
        && class.base.get() == super::type_rt(rt, &super::JS_TYPED_ARRAY_KINDS[ElemKind::U8 as usize])
    {
        return uint8_of_class(rt, class, bytes);
    }
    let (buffer, _) = array_buffer_from_vec(rt, bytes)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, buffer);
        crate::js_runtime::construct(rt, ctor, &[buffer])
    })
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
    Ok(int_value(string::utf8_length(text) as i64))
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

pub(super) fn base64_variant(url: bool, pad: bool) -> &'static base64_simd::Base64 {
    match (url, pad) {
        (false, true) => &base64_simd::STANDARD,
        (false, false) => &base64_simd::STANDARD_NO_PAD,
        (true, true) => &base64_simd::URL_SAFE,
        (true, false) => &base64_simd::URL_SAFE_NO_PAD,
    }
}

/// Padded standard base64 straight into the result string.
pub(in crate::js_runtime) fn base64_text(rt: &mut Rt, bytes: &[u8]) -> PyResult<Value> {
    base64_string(rt, bytes, false, true)
}

fn base64_string(rt: &mut Rt, bytes: &[u8], url: bool, pad: bool) -> PyResult<Value> {
    let codec = base64_variant(url, pad);
    // SAFETY: encode initializes exactly encoded_length bytes, all ASCII. The source's
    // owner stays rooted across the result allocation and no guest code runs here.
    unsafe {
        string::from_latin1_fill(rt, codec.encoded_length(bytes.len()), |units| {
            let _ = codec.encode(bytes, base64_simd::Out::from_uninit_slice(units));
            true
        })
    }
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

/// Packs successive 6-bit digits into bytes, dropping leftover bits of a partial group.
#[derive(Default)]
struct Sextets {
    accumulator: u32,
    bits: u32,
}

impl Sextets {
    fn push(&mut self, value: u32) -> Option<u8> {
        self.accumulator = (self.accumulator << 6) | value;
        self.bits += 6;
        if self.bits >= 8 {
            self.bits -= 8;
            let byte = (self.accumulator >> self.bits) as u8;
            self.accumulator &= (1 << self.bits) - 1;
            return Some(byte);
        }
        None
    }
}

fn encode_base64(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let range = Range::of(rt, arg(args, 1), arg(args, 2))?;
    let url = js_truthy(arg(args, 3));
    with_source(rt, arg(args, 0), |rt, bytes| {
        let (start, end) = range.clamp(bytes.len());
        base64_string(rt, &bytes[start..end], url, !url)
    })
}

/// Node's lenient decoder: both alphabets, other characters skipped, `=` ends the data.
fn decode_base64(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_arg(rt, args, 0)?;
    let mut out = Vec::with_capacity(string::len(text) / 4 * 3 + 3);
    let mut sextets = Sextets::default();
    for point in string::code_points(text) {
        if point == u32::from(b'=') {
            break;
        }
        if let Some(byte) = sextet(point, true).and_then(|value| sextets.push(value)) {
            out.push(byte);
        }
    }
    uint8_from_vec(rt, out)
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
fn forgiving_base64_decode(text: Gc<Str>) -> Option<Vec<u8>> {
    let length = forgiving_length(string::code_points(text))?;
    let mut out = Vec::with_capacity(length);
    decode_validated(string::code_points(text), |byte| out.push(byte));
    Some(out)
}

/// Decode directly into exact-sized Latin-1 VM storage. Validate before allocating:
/// an invalid input has no result allocation, even under allocation observation.
pub(in crate::js_runtime) fn forgiving_base64_text(rt: &mut Rt, text: Gc<Str>) -> PyResult<Option<Value>> {
    if let Some(input) = string::narrow_units(&text) {
        decode_text(rt, || input.iter().copied().map(u32::from))
    } else {
        decode_text(rt, || string::code_points(text))
    }
}

fn decode_text<I: Iterator<Item = u32>>(rt: &mut Rt, points: impl Fn() -> I) -> PyResult<Option<Value>> {
    let Some(length) = forgiving_length(points()) else { return Ok(None) };
    // SAFETY: each run of four digits produces three bytes, and a final run of two or
    // three produces one or two. `forgiving_length` counted exactly these same digits.
    unsafe {
        string::from_latin1_fill(rt, length, |units| {
            let mut slots = units.iter_mut();
            let mut high = 0;
            decode_validated(points(), |byte| {
                slots.next().expect("validated base64 length").write(byte);
                high |= byte;
            });
            high < 128
        })
    }.map(Some)
}

/// Without whitespace, unpadded lengths 0, 2 and 3 (mod 4) are valid. Padding, if present,
/// must exactly finish the last four-digit group.
fn forgiving_length(input: impl Iterator<Item = u32>) -> Option<usize> {
    let mut digits = 0usize;
    let mut padding = 0;
    for point in input {
        match point {
            0x09 | 0x0A | 0x0C | 0x0D | 0x20 => {}
            0x3D if padding < 2 => padding += 1,
            _ if padding == 0 && sextet(point, false).is_some() => digits += 1,
            _ => return None,
        }
    }
    let tail = digits % 4;
    if tail == 1 || (padding != 0 && tail + padding != 4) {
        return None;
    }
    Some(digits / 4 * 3 + tail.saturating_sub(1))
}

/// The caller already validated the alphabet and padding, so non-digits can be skipped.
fn decode_validated(input: impl Iterator<Item = u32>, mut emit: impl FnMut(u8)) {
    let mut sextets = Sextets::default();
    for point in input {
        if let Some(byte) = sextet(point, false).and_then(|value| sextets.push(value)) {
            emit(byte);
        }
    }
}

fn encode_hex(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let range = Range::of(rt, arg(args, 1), arg(args, 2))?;
    with_source(rt, arg(args, 0), |rt, bytes| {
        let (start, end) = range.clamp(bytes.len());
        lower_hex(rt, &bytes[start..end])
    })
}

/// A string of the lowercase hex digits of `bytes`, written in place.
fn lower_hex(rt: &mut Rt, bytes: &[u8]) -> PyResult<Value> {
    string::from_ascii_fn(rt, bytes.len() * 2, |out| objects::hex::encode_lower(bytes, out))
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

/// `Bun.indexOfLine(buffer, offset?)`. The offset is a Number (`ToNumber`, truncated) or a
/// BigInt, saturated to 64 bits as Bun's `coerce(i64)` does.
///
/// # Errors
/// Bun's `ERR_INVALID_ARG_TYPE` `TypeError` when `buffer` is no `ArrayBuffer`, typed array or
/// `DataView` (before the offset is read); errors of the offset's `valueOf`.
fn index_of_line(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let buffer = arg(args, 0);
    if js_bytes(&buffer).is_none() {
        return Err(invalid_arguments(rt, "buffer must be an ArrayBuffer or ArrayBufferView"));
    }
    let offset = arg(args, 1);
    let offset = if objects::int::js_object(offset).is_some() {
        match objects::int::operand_small(offset) {
            Some(small) => small.clamp(i64::MIN.into(), i64::MAX.into()) as i64,
            None if objects::int::is_negative(offset) => i64::MIN,
            None => i64::MAX,
        }
    } else {
        // Saturating, as is the cast of an infinity.
        to_integer_or_infinity(rt, offset)? as i64
    };
    // The offset's coercion may have detached the buffer: then it has no bytes.
    let Some(Some((cell, data, length, _))) = js_bytes(&buffer) else { return Ok(int_value(-1)) };
    // SAFETY: the live span `cell` keeps; nothing runs while the slice exists.
    let found = line_index(unsafe { slice::from_raw_parts(data, length) }, offset);
    drop(cell);
    Ok(int_value(found))
}

/// The offset of the first `\n` in `bytes` at or after `offset` (a negative one counts from 0),
/// or -1: `Bun.indexOfLine` past its coercions, for compiled code too.
#[inline]
pub fn line_index(bytes: &[u8], offset: i64) -> i64 {
    let start = usize::try_from(offset).unwrap_or(0);
    let Some(rest) = bytes.get(start..) else { return -1 };
    memchr::memchr(b'\n', rest).map_or(-1, |at| (start + at) as i64)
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

// ---------------------------------------------------------------------------------------
// `Uint8Array` base64 and hex (`toBase64`, `toHex`, `setFromBase64`, `setFromHex`,
// `Uint8Array.fromBase64`, `Uint8Array.fromHex`).
// ---------------------------------------------------------------------------------------

/// A static method of `Uint8Array` (receiver ignored).
const fn static_fn(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::static_method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

/// The own methods of `Uint8Array` and `Uint8Array.prototype`.
pub(super) static UINT8_METHODS: &[MethodDef] = &[
    function("toBase64", to_base64),
    function("toHex", to_hex),
    function("setFromBase64", set_from_base64),
    function("setFromHex", set_from_hex),
    static_fn("fromBase64", from_base64),
    static_fn("fromHex", from_hex),
];

/// `ValidateUint8Array`: a `Uint8Array` (or subclass) receiver.
fn this_uint8<'a>(rt: &mut Rt, this: &'a Value, method: &str) -> PyResult<&'a JsTypedArray> {
    match typed_array(this) {
        Some(array) if array.kind() == ElemKind::U8 => Ok(array),
        _ => Err(type_error(rt, format_args!("Uint8Array.prototype.{method} called on incompatible receiver"))),
    }
}

/// `GetOptionsObject`: `undefined`, or an object.
fn options_object(rt: &mut Rt, options: Value) -> PyResult<Value> {
    if !options.is_undefined() && is_primitive(options) {
        return Err(type_error(rt, "The options argument must be an object"));
    }
    Ok(options)
}

/// A string option of `options` (`None` when absent).
fn text_option(rt: &mut Rt, options: Value, key: &'static str) -> PyResult<Option<String>> {
    if options.is_undefined() {
        return Ok(None);
    }
    let key_value = name(rt, key)?;
    let raw = get_prop(rt, options, key_value)?;
    if raw.is_undefined() {
        return Ok(None);
    }
    match Gc::<Str>::downcast(raw) {
        Some(text) => Ok(Some(rust_text(text))),
        None => Err(type_error(rt, format_args!("The {key} option must be a string"))),
    }
}

/// The `alphabet` option: `true` for `"base64url"`.
fn url_alphabet(rt: &mut Rt, options: Value) -> PyResult<bool> {
    match text_option(rt, options, "alphabet")?.as_deref() {
        None | Some("base64") => Ok(false),
        Some("base64url") => Ok(true),
        Some(_) => Err(type_error(rt, "The alphabet option must be \"base64\" or \"base64url\"")),
    }
}

/// The `lastChunkHandling` option of base64 decoding.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LastChunk {
    Loose,
    Strict,
    StopBeforePartial,
}

fn last_chunk_option(rt: &mut Rt, options: Value) -> PyResult<LastChunk> {
    match text_option(rt, options, "lastChunkHandling")?.as_deref() {
        None | Some("loose") => Ok(LastChunk::Loose),
        Some("strict") => Ok(LastChunk::Strict),
        Some("stop-before-partial") => Ok(LastChunk::StopBeforePartial),
        Some(_) => Err(type_error(rt, "The lastChunkHandling option must be \"loose\", \"strict\" or \"stop-before-partial\"")),
    }
}

/// What a decode produced: the input consumed, the bytes, and whether it stopped on an
/// error (the bytes before it stay valid).
struct Decoded {
    read: usize,
    bytes: Vec<u8>,
    error: bool,
}

const fn is_ascii_whitespace(point: u32) -> bool {
    matches!(point, 0x09 | 0x0A | 0x0C | 0x0D | 0x20)
}

/// `DecodeFinalBase64Chunk` of 2 or 3 sextets; `false` when `strict` and padding bits are set.
fn decode_final_chunk(chunk: &[u32], strict: bool, out: &mut Vec<u8>) -> bool {
    let group = chunk.iter().enumerate().fold(0_u32, |group, (index, &value)| group | (value << (18 - 6 * index)));
    let bytes = group.to_be_bytes();
    let kept = chunk.len() - 1;
    if strict && bytes[1 + kept] != 0 {
        return false;
    }
    out.extend_from_slice(&bytes[1..=kept]);
    true
}

/// `FromBase64`: decodes at most `max` bytes of `input` (code points).
fn base64_decode(input: &[u32], url: bool, last: LastChunk, max: usize) -> Decoded {
    let mut out = Decoded { read: 0, bytes: Vec::with_capacity((input.len() / 4 * 3).min(max)), error: false };
    if max == 0 {
        return out;
    }
    let length = input.len();
    let skip = |mut index: usize| {
        while index < length && is_ascii_whitespace(input[index]) {
            index += 1;
        }
        index
    };
    let (mut chunk, mut chunk_length, mut index) = ([0_u32; 4], 0, 0);
    loop {
        index = skip(index);
        if index == length {
            if chunk_length > 0 {
                match last {
                    LastChunk::StopBeforePartial => return out,
                    LastChunk::Loose if chunk_length > 1 => {
                        decode_final_chunk(&chunk[..chunk_length], false, &mut out.bytes);
                    }
                    _ => {
                        out.error = true;
                        return out;
                    }
                }
            }
            out.read = length;
            return out;
        }
        let mut point = input[index];
        index += 1;
        if point == u32::from(b'=') {
            if chunk_length < 2 {
                out.error = true;
                return out;
            }
            index = skip(index);
            if chunk_length == 2 {
                if index == length {
                    out.error = last != LastChunk::StopBeforePartial;
                    return out;
                }
                if input[index] == u32::from(b'=') {
                    index = skip(index + 1);
                }
            }
            if index < length || !decode_final_chunk(&chunk[..chunk_length], last == LastChunk::Strict, &mut out.bytes) {
                out.error = true;
                return out;
            }
            out.read = length;
            return out;
        }
        if url {
            point = match char::from_u32(point) {
                Some('+' | '/') => u32::MAX,
                Some('-') => u32::from(b'+'),
                Some('_') => u32::from(b'/'),
                _ => point,
            };
        }
        let Some(value) = sextet(point, false) else {
            out.error = true;
            return out;
        };
        let remaining = max - out.bytes.len();
        if (remaining == 1 && chunk_length == 2) || (remaining == 2 && chunk_length == 3) {
            return out;
        }
        chunk[chunk_length] = value;
        chunk_length += 1;
        if chunk_length == 4 {
            let group = (chunk[0] << 18) | (chunk[1] << 12) | (chunk[2] << 6) | chunk[3];
            out.bytes.extend_from_slice(&group.to_be_bytes()[1..]);
            chunk_length = 0;
            out.read = index;
            if out.bytes.len() == max {
                return out;
            }
        }
    }
}

/// `FromHex`: decodes at most `max` bytes of `input` (code points).
fn hex_decode(input: &[u32], max: usize) -> Decoded {
    let mut out = Decoded { read: 0, bytes: Vec::with_capacity((input.len() / 2).min(max)), error: false };
    if input.len() % 2 != 0 {
        out.error = true;
        return out;
    }
    let digit = |point: u32| char::from_u32(point).and_then(|c| c.to_digit(16));
    while out.read < input.len() && out.bytes.len() < max {
        let (Some(high), Some(low)) = (digit(input[out.read]), digit(input[out.read + 1])) else {
            out.error = true;
            return out;
        };
        out.bytes.push(((high << 4) | low) as u8);
        out.read += 2;
    }
    out
}

/// `{ read, written }`.
fn read_written(rt: &mut Rt, read: usize, written: usize) -> PyResult<Value> {
    let result = dict::new(rt)?;
    let target = Gc::<Dict>::exact(result).expect("fresh dict");
    put(rt, target, "read", int_value(read as i64))?;
    put(rt, target, "written", int_value(written as i64))?;
    Ok(result)
}

/// Writes decoded bytes into the receiver's live span (refusing a detached one), then raises
/// the `SyntaxError` of a failed decode or returns `{ read, written }`.
fn write_decoded(rt: &mut Rt, array: &JsTypedArray, decoded: &Decoded, what: &str) -> PyResult<Value> {
    let Some((data, length)) = array.span() else {
        return Err(type_error(rt, "Cannot write into a detached ArrayBuffer"));
    };
    let written = decoded.bytes.len().min(length);
    // SAFETY: `written` bytes fit the live, writable span; `bytes` is a distinct Rust buffer.
    unsafe { ptr::copy_nonoverlapping(decoded.bytes.as_ptr(), data, written) };
    if decoded.error {
        return Err(syntax_error(rt, format_args!("The input is not valid {what}")));
    }
    read_written(rt, decoded.read, written)
}

/// The string argument at `index` as code points.
fn code_point_arg(rt: &mut Rt, args: &[Value], index: usize) -> PyResult<Vec<u32>> {
    let text = text_arg(rt, args, index)?;
    Ok(string::code_points(text).collect())
}

fn to_base64(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    this_uint8(rt, &this, "toBase64")?;
    let options = options_object(rt, arg(args, 0))?;
    let url = url_alphabet(rt, options)?;
    let omit_padding = if options.is_undefined() {
        false
    } else {
        let key = name(rt, "omitPadding")?;
        js_truthy(get_prop(rt, options, key)?)
    };
    let array = this_uint8(rt, &this, "toBase64")?;
    let Some((data, length)) = array.span() else {
        return Err(type_error(rt, "Cannot perform Uint8Array.prototype.toBase64 on a detached ArrayBuffer"));
    };
    // SAFETY: the live span; no guest code runs while the slice exists.
    base64_string(rt, unsafe { slice::from_raw_parts(data, length) }, url, !omit_padding)
}

fn to_hex(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    let array = this_uint8(rt, &this, "toHex")?;
    let Some((data, length)) = array.span() else {
        return Err(type_error(rt, "Cannot perform Uint8Array.prototype.toHex on a detached ArrayBuffer"));
    };
    // SAFETY: the live span; no guest code runs while the slice exists.
    lower_hex(rt, unsafe { slice::from_raw_parts(data, length) })
}

fn set_from_base64(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let array = this_uint8(rt, &this, "setFromBase64")?;
    if array.is_readonly() {
        return Err(type_error(rt, "Cannot perform Uint8Array.prototype.setFromBase64 on an immutable ArrayBuffer"));
    }
    let input = code_point_arg(rt, args, 0)?;
    let options = options_object(rt, arg(args, 1))?;
    let url = url_alphabet(rt, options)?;
    let last = last_chunk_option(rt, options)?;
    let array = this_uint8(rt, &this, "setFromBase64")?;
    let Some((_, length)) = array.span() else {
        return Err(type_error(rt, "Cannot perform Uint8Array.prototype.setFromBase64 on a detached ArrayBuffer"));
    };
    let decoded = base64_decode(&input, url, last, length);
    write_decoded(rt, array, &decoded, "base64")
}

fn set_from_hex(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let array = this_uint8(rt, &this, "setFromHex")?;
    if array.is_readonly() {
        return Err(type_error(rt, "Cannot perform Uint8Array.prototype.setFromHex on an immutable ArrayBuffer"));
    }
    let input = code_point_arg(rt, args, 0)?;
    let Some((_, length)) = array.span() else {
        return Err(type_error(rt, "Cannot perform Uint8Array.prototype.setFromHex on a detached ArrayBuffer"));
    };
    let decoded = hex_decode(&input, length);
    write_decoded(rt, array, &decoded, "hex")
}

fn from_base64(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let input = code_point_arg(rt, args, 0)?;
    let options = options_object(rt, arg(args, 1))?;
    let url = url_alphabet(rt, options)?;
    let last = last_chunk_option(rt, options)?;
    let decoded = base64_decode(&input, url, last, usize::MAX);
    if decoded.error {
        return Err(syntax_error(rt, "The input is not valid base64"));
    }
    uint8_from_vec(rt, decoded.bytes)
}

fn from_hex(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let input = code_point_arg(rt, args, 0)?;
    let decoded = hex_decode(&input, usize::MAX);
    if decoded.error {
        return Err(syntax_error(rt, "The input is not valid hex"));
    }
    uint8_from_vec(rt, decoded.bytes)
}
