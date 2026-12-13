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

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{ErrArg, Exc, Gc, Intrinsic, MethodDef, NativeFn, PyResult, Rt, buffer, list};

use super::element::{ElemKind, to_index, to_integer_or_infinity};
use super::{
    BackingCell, BytePin, JsTypedArray, ViewPlan, alloc_typed_array, alloc_u8_filled, alloc_u8_vec,
    array_buffer_from_vec, js_bytes, kind_class, typed_array,
};
use crate::js_runtime::js_error::invalid_arguments;
use crate::js_runtime::ops_helpers::{get_prop, is_primitive, js_to_string, js_truthy};
use crate::js_runtime::{
    add_natives, arg, from_utf16, int_value, js_receivers, name, rust_text, syntax_error,
    type_error,
};

/// A native codec function (receiver `None`).
const fn function(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

static FUNCTIONS: &[MethodDef] = &[
    function("encodeUtf8", encode_utf8).as_intrinsic(Intrinsic::ByteEncodeUtf8),
    function("encodeUtf8Buffer", encode_utf8_buffer).as_intrinsic(Intrinsic::ByteEncodeUtf8Buffer),
    function("encodeUtf8Into", encode_utf8_into).as_intrinsic(Intrinsic::ByteEncodeInto),
    function("encodeInto", encode_into_obj),
    function("decodeUtf8", decode_utf8).as_intrinsic(Intrinsic::ByteDecodeUtf8),
    function("utf8CompleteLength", utf8_complete_length).as_intrinsic(Intrinsic::ByteUtf8CompleteLength),
    function("utf8ByteLength", utf8_byte_length).as_intrinsic(Intrinsic::ByteUtf8Length),
    function("encodeLatin1", encode_latin1).as_intrinsic(Intrinsic::ByteEncodeLatin1),
    function("decodeLatin1", decode_latin1).as_intrinsic(Intrinsic::ByteDecodeLatin1),
    function("decodeAscii", decode_ascii).as_intrinsic(Intrinsic::ByteDecodeAscii),
    function("decodeWindows1252", decode_windows1252).as_intrinsic(Intrinsic::ByteDecodeWindows1252),
    function("encodeUtf16le", encode_utf16le).as_intrinsic(Intrinsic::ByteEncodeUtf16),
    function("decodeUtf16le", decode_utf16le).as_intrinsic(Intrinsic::ByteDecodeUtf16Le),
    function("decodeUtf16be", decode_utf16be).as_intrinsic(Intrinsic::ByteDecodeUtf16Be),
    function("encodeBase64", encode_base64).as_intrinsic(Intrinsic::ByteEncodeBase64),
    function("decodeBase64", decode_base64).as_intrinsic(Intrinsic::ByteDecodeBase64),
    function("decodeBase64Strict", decode_base64_strict),
    function("encodeHex", encode_hex).as_intrinsic(Intrinsic::ByteEncodeHex),
    function("decodeHex", decode_hex).as_intrinsic(Intrinsic::ByteDecodeHex),
    function("bufferToString", buffer_to_string),
    function("bufferFromString", buffer_from_string),
    function("bufferFromExport", buffer_from_export),
    function("decodeWhole", decode_whole),
    function("compare", compare).as_intrinsic(Intrinsic::ByteCompare),
    function("indexOf", index_of).as_intrinsic(Intrinsic::ByteIndexOf),
    function("lastIndexOf", last_index_of).as_intrinsic(Intrinsic::ByteLastIndexOf),
    function("indexOfLine", index_of_line).as_intrinsic(Intrinsic::IndexOfLine).with_js_length(1),
    function("fillPattern", fill_pattern).as_intrinsic(Intrinsic::ByteFillPattern),
    function("copyBytes", copy_bytes).as_intrinsic(Intrinsic::ByteCopy),
];

/// Codec natives installed as methods (they take `this`).
static METHODS: &[MethodDef] = &js_receivers([function("textEncode", text_encode)]);

/// A fresh dict of the codec functions.
pub(super) fn natives(rt: &mut Rt) -> PyResult<Value> {
    let value = dict::new(rt)?;
    let target = Gc::<Dict>::exact(value).expect("fresh dict");
    add_natives(rt, target, FUNCTIONS)?;
    add_natives(rt, target, METHODS)?;
    add_natives(rt, target, super::node_buffer::FUNCTIONS)?;
    add_natives(rt, target, super::node_pool::FUNCTIONS)?;
    Ok(value)
}

// ---------------------------------------------------------------------------------------
// Sources, destinations and results.
// ---------------------------------------------------------------------------------------

/// Lends the bytes of `value` as a raw span: the live bytes of a JS buffer object (its cell
/// kept alive meanwhile) or a pinned C-contiguous Python export. `body` runs no guest code.
fn with_source_raw<R>(rt: &mut Rt, value: Value, body: impl FnOnce(&mut Rt, *const u8, usize) -> PyResult<R>) -> PyResult<R> {
    with_span(rt, value, false, body)
}

fn with_span<R>(
    rt: &mut Rt, value: Value, empty_on_detach: bool, body: impl FnOnce(&mut Rt, *const u8, usize) -> PyResult<R>,
) -> PyResult<R> {
    match js_bytes(&value) {
        Some(Some((cell, data, length, _))) => {
            let result = body(rt, data, length);
            drop(cell);
            result
        }
        Some(None) if empty_on_detach => body(rt, [].as_ptr(), 0),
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

/// Lends bytes for a decoding or comparison operation; a detached source has no bytes.
fn with_codec_source<R>(rt: &mut Rt, value: Value, body: impl FnOnce(&mut Rt, &[u8]) -> PyResult<R>) -> PyResult<R> {
    with_span(rt, value, true, |rt, data, length| {
        // SAFETY: the live span is pinned for the body, which only reads storage.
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
    // SAFETY: the cell pins the live bytes through the snapshot.
    unsafe { snapshot_bytes(rt, &cell, data, len) }
}

/// Copies a pinned span, using relaxed byte loads when the storage may be shared.
///
/// # Safety
/// `data..data + len` stays live in `cell` until this returns.
pub(in crate::js_runtime) unsafe fn snapshot_bytes(
    rt: &mut Rt, cell: &BackingCell, data: *const u8, len: usize,
) -> PyResult<Vec<u8>> {
    let mut result = Vec::new();
    result.try_reserve_exact(len).map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    if cell.can_compare() {
        // SAFETY: `cell` keeps the private, unexported span live for the copy.
        result.extend_from_slice(unsafe { slice::from_raw_parts(data, len) });
    } else {
        use core::sync::atomic::{AtomicU8, Ordering};
        for offset in 0..len {
            // SAFETY: `cell` keeps every byte of the span live and u8 has byte alignment.
            result.push(unsafe { AtomicU8::from_ptr(data.add(offset).cast_mut()) }.load(Ordering::Relaxed));
        }
    }
    Ok(result)
}

type WritableSpan = (super::BytePin, *mut u8, usize);

/// The live, writable span of a JS buffer object, looked up after every conversion; it is
/// written only through raw pointers before the call returns.
fn target(rt: &mut Rt, value: Value) -> PyResult<WritableSpan> {
    target_or_detached(rt, value)?.ok_or_else(|| type_error(rt, "Cannot write into a detached ArrayBuffer"))
}

/// The writable span, or `None` when a buffer view no longer has live bytes.
fn target_or_detached(rt: &mut Rt, value: Value) -> PyResult<Option<WritableSpan>> {
    match js_bytes(&value) {
        Some(Some((cell, data, length, true))) => Ok(Some((cell, data, length))),
        Some(Some(_)) => Err(type_error(rt, "Cannot write into a read-only buffer")),
        Some(None) => Ok(None),
        None => Err(type_error(rt, "The target must be an ArrayBuffer, a typed array or a DataView")),
    }
}

/// The live, writable bytes of a JS buffer object (an `ArrayBuffer`, `SharedArrayBuffer`,
/// typed array or `DataView`), lent to `body`, which runs no guest code and does not
/// allocate (a system call reading into it).
///
/// # Errors
/// A `TypeError` for read-only, detached or non-buffer values.
pub fn with_target<R>(rt: &mut Rt, value: Value, body: impl FnOnce(&mut [u8]) -> R) -> PyResult<R> {
    let (cell, data, length) = target(rt, value)?;
    // SAFETY: the span is live and writable; `cell` keeps the storage alive and nothing else
    // touches it while `body`, which runs no guest code, holds it.
    let result = body(unsafe { slice::from_raw_parts_mut(data, length) });
    drop(cell);
    Ok(result)
}

/// Lends the live bytes of two JS byte sources (an `ArrayBuffer`, `SharedArrayBuffer`, typed
/// array or `DataView`; a detached one is empty) to `body`, which runs no guest code and
/// writes no buffer storage; `None` when either value is not a byte source.
pub fn with_byte_sources<R>(left: Value, right: Value, body: impl FnOnce(&[u8], &[u8]) -> R) -> Option<R> {
    fn span(bytes: &Option<(BytePin, *mut u8, usize, bool)>) -> &[u8] {
        match bytes {
            // SAFETY: the span is live while its pin, held with it, is; the caller's body
            // runs no guest code and writes no buffer storage.
            Some((_, data, length, _)) => unsafe { slice::from_raw_parts(*data, *length) },
            None => &[],
        }
    }
    let (left, right) = (js_bytes(&left)?, js_bytes(&right)?);
    Some(body(span(&left), span(&right)))
}

/// A `Uint8Array` holding `bytes`: inline when short, else taking over the allocation.
pub fn uint8_from_vec(rt: &mut Rt, bytes: Vec<u8>) -> PyResult<Value> {
    let class = kind_class(rt, ElemKind::U8)?;
    uint8_of_class(rt, class, bytes)
}

fn uint8_of_class(rt: &mut Rt, class: Gc<objects::typeobj::Type>, bytes: Vec<u8>) -> PyResult<Value> {
    alloc_u8_vec(rt, class, bytes)
}

/// A string argument.
fn text_arg(rt: &mut Rt, args: &[Value], index: usize) -> PyResult<Gc<Str>> {
    Gc::<Str>::downcast(arg(args, index)).ok_or_else(|| type_error(rt, "The argument must be of type string"))
}

/// Optional `start`/`end` byte offsets, converted before any storage is lent.
#[derive(Clone, Copy)]
struct Range {
    start: i64,
    end: i64,
}

impl Range {
    fn of(rt: &mut Rt, start: Value, end: Value) -> PyResult<Self> {
        let start = offset(rt, start, 0)?;
        let end = offset(rt, end, i64::MAX)?;
        Ok(Self { start, end })
    }

    /// `start..end` clamped into `0..=length` (`end` not before `start`).
    fn clamp(self, length: usize) -> (usize, usize) {
        let bound = |offset: i64| (offset.max(0) as u64).min(length as u64) as usize;
        let start = bound(self.start);
        (start, bound(self.end).max(start))
    }
}

/// A byte offset after `ToIntegerOrInfinity`, saturated beyond the maximum storage length.
fn offset(rt: &mut Rt, value: Value, default: i64) -> PyResult<i64> {
    if value.is_int() {
        Ok(value.as_int())
    } else if value.is_undefined() {
        Ok(default)
    } else {
        Ok(to_integer_or_infinity(rt, value)? as i64)
    }
}

/// The scalars of a JS string with their UTF-16 lengths: surrogate code points stored as a
/// pair join into one scalar, lone surrogates become U+FFFD (WHATWG UTF-8 encode).
pub(super) fn scalars(text: Gc<Str>) -> impl Iterator<Item = (char, usize)> {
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
    encode_bytes(rt, text, ByteEncode::Utf8)
}

/// `TextEncoder.prototype.encode(input = "")`: the UTF-8 of `ToString(input)` (lone
/// surrogates as U+FFFD) in a new `Uint8Array`.
fn text_encode(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    // `args[0]` is `this` (a `js_receiver` method), which the encoding never reads.
    let input = arg(args, 1);
    let text = if input.is_undefined() {
        string::from_latin1(rt, b"")?
    } else if Gc::<Str>::exact(input).is_some() {
        input
    } else {
        js_to_string(rt, input)?
    };
    let text = Gc::<Str>::exact(text).expect("ToString returns a str");
    encode_bytes(rt, text, ByteEncode::Utf8)
}

fn encode_utf8_buffer(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_arg(rt, args, 0)?;
    let ctor = arg(args, 1);
    let result = encode_buffer(rt, text, ctor)?;
    if result != Value::UNBOUND {
        return Ok(result);
    }
    let bytes = utf8_of(rt, text)?;
    let (buffer, _) = array_buffer_from_vec(rt, bytes)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, buffer);
        crate::js_runtime::construct(rt, ctor, &[buffer])
    })
}

fn buffer_encoder_class(rt: &Rt, ctor: Value) -> Option<Gc<objects::typeobj::Type>> {
    super::type_rt(rt, &super::NODE_BUFFER).filter(|class| {
        ctor == class.value(rt)
            && class.base.get() == super::type_rt(rt, &super::JS_TYPED_ARRAY_KINDS[ElemKind::U8 as usize])
    })
}

/// Whether `ctor` is the registered Buffer fast class, without observable construction.
pub fn is_buffer_encoder_class(rt: &Rt, ctor: Value) -> bool {
    buffer_encoder_class(rt, ctor).is_some()
}

/// Encodes directly into the registered Buffer class, or declines an observable constructor.
#[inline]
pub fn encode_buffer(rt: &mut Rt, text: Gc<Str>, ctor: Value) -> PyResult<Value> {
    if let Some(class) = buffer_encoder_class(rt, ctor) {
        let bytes = utf8_of(rt, text)?;
        uint8_of_class(rt, class, bytes)
    } else {
        Ok(Value::UNBOUND)
    }
}

fn encode_utf8_into(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_arg(rt, args, 0)?;
    let offset = to_index(rt, arg(args, 2), "offset")?;
    let Some((cell, data, length)) = target_or_detached(rt, arg(args, 1))? else {
        return encode_counts(rt, 0, 0);
    };
    // SAFETY: the cell pins the writable span until the result is built.
    let result = unsafe { encode_into(rt, text, data, length, offset) };
    drop(cell);
    result
}

/// `encodeInto(text, dest)`: `TextEncoder.encodeInto`'s `{ read, written }` for a string
/// and a `Uint8Array` (any class); `undefined` for other arguments.
fn encode_into_obj(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (text, destination) = (arg(args, 0), arg(args, 1));
    let Some(text) = Gc::<Str>::exact(text) else { return Ok(Value::UNDEFINED) };
    if typed_array(&destination).is_none_or(|array| array.kind() != ElemKind::U8) {
        return Ok(Value::UNDEFINED);
    }
    let (read, written) = match js_bytes(&destination) {
        Some(Some((cell, data, length, true))) => {
            let counts = utf8_into(text, data, length, 0);
            drop(cell);
            counts
        }
        Some(Some(_)) => return Ok(Value::UNDEFINED),
        _ => (0, 0),
    };
    read_written(rt, read, written)
}

/// Writes the UTF-8 of `text` into `data[start..length]`, whole characters only (a lone
/// surrogate as U+FFFD); the UTF-16 units read and the bytes written.
fn utf8_into(text: Gc<Str>, data: *mut u8, length: usize, start: usize) -> (usize, usize) {
    let (mut written, mut read) = (start, 0_usize);
    // An ASCII prefix is its own UTF-8: one copy of as much of it as fits.
    if let Some(units) = string::narrow_units(&text) {
        let ascii = if string::is_ascii(text) {
            units.len()
        } else {
            units.iter().position(|&unit| unit >= 0x80).unwrap_or(units.len())
        };
        let count = ascii.min(length - start);
        // SAFETY: `start + count <= length` inside the live, writable span; the string's
        // storage is not the buffer's.
        unsafe { ptr::copy_nonoverlapping(units.as_ptr(), data.add(start), count) };
        written += count;
        read += count;
        if count < ascii || ascii == units.len() {
            return (read, written - start);
        }
    }
    for (scalar, units) in scalars(text).skip(read) {
        let mut scratch = [0; 4];
        let encoded = scalar.encode_utf8(&mut scratch).as_bytes();
        if encoded.len() > length - written {
            break;
        }
        // SAFETY: the full encoded scalar fits in the remaining writable span.
        unsafe { ptr::copy_nonoverlapping(encoded.as_ptr(), data.add(written), encoded.len()) };
        written += encoded.len();
        read += units;
    }
    (read, written - start)
}

/// Writes complete UTF-8 scalars into the destination, returning the UTF-16 and byte counts.
///
/// # Safety
/// `data` is writable for `length` bytes and remains live through the result allocation.
#[inline]
pub unsafe fn encode_into(rt: &mut Rt, text: Gc<Str>, data: *mut u8, length: usize, offset: usize) -> PyResult<Value> {
    let (read, written) = utf8_into(text, data, length, offset.min(length));
    encode_counts(rt, read, written)
}

#[inline]
fn encode_counts(rt: &mut Rt, read: usize, written: usize) -> PyResult<Value> {
    list::from_slice(rt, &[int_value(read as i64), int_value(written as i64)])
}

/// UTF-8 maximal-subpart replacement without re-encoding each replacement as UTF-8.
fn lossy_points(bytes: &[u8]) -> impl Iterator<Item = u32> {
    bytes.utf8_chunks().flat_map(|chunk| {
        let replacement = (!chunk.invalid().is_empty()).then_some(u32::from(char::REPLACEMENT_CHARACTER));
        chunk.valid().chars().map(u32::from).chain(replacement)
    })
}

/// A string from UTF-8 bytes: valid spans use the compact decoder; short lossy spans
/// keep their decoded units on the stack, and longer ones fill the final string directly.
fn utf8_text(rt: &mut Rt, bytes: &[u8], fatal: bool) -> PyResult<Value> {
    if bytes.is_ascii() {
        // SAFETY: all bytes are ASCII.
        return unsafe { string::from_ascii_unchecked(rt, bytes) };
    }
    const SHORT: usize = 32;
    if !fatal && bytes.len() <= SHORT {
        let mut points = [0; SHORT];
        let mut length = 0;
        for (index, point) in lossy_points(bytes).enumerate() {
            points[index] = point;
            length = index + 1;
        }
        return string::from_code_points(rt, &points[..length]);
    }
    if let Some((text, _)) = string::decode_utf8(rt, bytes, false)? {
        return Ok(text);
    }
    if fatal {
        return Err(type_error(rt, "The encoded data was not valid for encoding utf-8"));
    }
    let (length, maximum) = lossy_points(bytes).fold((0, 0), |(length, maximum), point| {
        (length + 1, maximum.max(point))
    });
    string::from_sized_code_points(rt, length, maximum, lossy_points(bytes))
}

fn decode_utf8(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let flags = i64::from(js_truthy(arg(args, 3))) | (i64::from(js_truthy(arg(args, 4))) << 1);
    decode_source(rt, args, ByteDecode::Utf8, flags)
}

/// The length of the prefix of `bytes` that ends on a character boundary, leaving out a
/// trailing sequence cut short (invalid bytes count as complete: they decode to U+FFFD).
#[inline]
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
        if needed <= back {
            return length;
        }
        let start = length - back;
        // A constrained first continuation may make an otherwise short sequence invalid now.
        if back > 1 && matches!((byte, bytes[start + 1]),
            (0xE0, 0x80..=0x9F) | (0xED, 0xA0..=0xBF) | (0xF0, 0x80..=0x8F) | (0xF4, 0x90..=0xBF)
        ) {
            return length;
        }
        return start;
    }
    length
}

fn utf8_complete_length(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let range = Range::of(rt, arg(args, 1), arg(args, 2))?;
    with_codec_source(rt, arg(args, 0), |_, bytes| {
        Ok(int_value(complete_span(bytes, range.start, range.end)))
    })
}

/// The UTF-8-complete prefix length in the given byte interval.
#[inline]
pub fn complete_span(bytes: &[u8], start: i64, end: i64) -> i64 {
    let (start, end) = (Range { start, end }).clamp(bytes.len());
    complete_prefix(&bytes[start..end]) as i64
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
    encode_bytes(rt, text, ByteEncode::Latin1)
}

fn decode_latin1(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    decode_source(rt, args, ByteDecode::Latin1, 0)
}

fn decode_ascii(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    decode_source(rt, args, ByteDecode::Ascii, 0)
}

/// windows-1252 code points of bytes `0x80..=0x9F` (the rest equal their byte).
const WINDOWS_1252: [u32; 32] = [
    0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x8D, 0x017D,
    0x8F, 0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x9D,
    0x017E, 0x0178,
];

fn decode_windows1252(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    decode_source(rt, args, ByteDecode::Windows1252, 0)
}

// ---------------------------------------------------------------------------------------
// UTF-16.
// ---------------------------------------------------------------------------------------

fn encode_utf16le(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_arg(rt, args, 0)?;
    encode_bytes(rt, text, ByteEncode::Utf16)
}

/// A string from UTF-16 bytes; unpaired surrogates become U+FFFD when `replace_lone`.
fn decode_utf16_bytes(rt: &mut Rt, bytes: &[u8], little: bool, replace_lone: bool) -> PyResult<Value> {
    let (pairs, odd) = bytes.as_chunks::<2>();
    let mut units: Vec<u16> = pairs.iter().map(|&pair| {
        if little { u16::from_le_bytes(pair) } else { u16::from_be_bytes(pair) }
    }).collect();
    if replace_lone {
        // At end of input a pending byte and a pending high surrogate produce one error.
        if !odd.is_empty() && !units.last().is_some_and(|last| (0xD800..0xDC00).contains(last)) {
            units.push(0xFFFD);
        }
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
}

fn decode_utf16le(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    decode_source(rt, args, ByteDecode::Utf16Le, i64::from(js_truthy(arg(args, 3))))
}

fn decode_utf16be(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    decode_source(rt, args, ByteDecode::Utf16Be, i64::from(js_truthy(arg(args, 3))))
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
    decode_source(rt, args, ByteDecode::Base64, i64::from(js_truthy(arg(args, 3))))
}

/// Node's lenient decoder: both alphabets, other characters skipped, `=` ends the data.
fn decode_base64(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_arg(rt, args, 0)?;
    encode_bytes(rt, text, ByteEncode::Base64)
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

/// Decode into Latin-1 VM storage. Validate before allocating: an invalid input has no
/// result allocation, even under allocation observation. A one-byte string decodes with
/// SIMD into scratch memory (on the stack when short), then becomes the string.
pub(in crate::js_runtime) fn forgiving_base64_text(rt: &mut Rt, text: Gc<Str>) -> PyResult<Option<Value>> {
    let Some(input) = string::narrow_units(&text) else {
        return decode_text(rt, || string::code_points(text));
    };
    let mut stack = [core::mem::MaybeUninit::<u8>::uninit(); 256];
    let mut heap = Vec::new();
    let scratch = if input.len() <= stack.len() {
        &mut stack[..input.len()]
    } else {
        heap.reserve_exact(input.len());
        &mut heap.spare_capacity_mut()[..input.len()]
    };
    match base64_simd::forgiving_decode(input, base64_simd::Out::from_uninit_slice(scratch)) {
        Ok(decoded) => string::from_latin1(rt, decoded).map(Some),
        Err(_) => Ok(None),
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
    decode_source(rt, args, ByteDecode::Hex, 0)
}

/// A string of the lowercase hex digits of `bytes`, written in place.
fn lower_hex(rt: &mut Rt, bytes: &[u8]) -> PyResult<Value> {
    string::from_ascii_fn(rt, bytes.len() * 2, |out| objects::hex::encode_lower(bytes, out))
}

/// Node's hex decoder: pairs of hex digits until the first invalid pair.
fn decode_hex(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_arg(rt, args, 0)?;
    encode_bytes(rt, text, ByteEncode::Hex)
}

// ---------------------------------------------------------------------------------------
// Shared string and byte conversions.
// ---------------------------------------------------------------------------------------

/// The string-to-byte formats used by `Buffer` and `TextEncoder`.
#[repr(i64)]
#[derive(Clone, Copy)]
pub enum ByteEncode {
    /// WHATWG UTF-8, replacing lone surrogates.
    Utf8,
    /// The low byte of each UTF-16 unit.
    Latin1,
    /// Little-endian UTF-16.
    Utf16,
    /// Node's forgiving base64 (both alphabets).
    Base64,
    /// Pairs of hex digits up to the first invalid pair.
    Hex,
}

/// The byte-to-string formats used by `Buffer` and `TextDecoder`.
#[repr(i64)]
#[derive(Clone, Copy)]
pub enum ByteDecode {
    /// UTF-8; flags request fatal errors (1) and BOM stripping (2).
    Utf8,
    /// The byte as a Unicode code point.
    Latin1,
    /// The byte with its high bit cleared.
    Ascii,
    /// WHATWG Windows-1252.
    Windows1252,
    /// Little-endian UTF-16; flag 1 replaces lone surrogates.
    Utf16Le,
    /// Big-endian UTF-16; flag 1 replaces lone surrogates.
    Utf16Be,
    /// Base64, or unpadded base64url with flag 1.
    Base64,
    /// Lowercase hex.
    Hex,
}

/// Converts a guarded string to a fresh `Uint8Array` without running a user constructor.
#[inline]
pub fn encode_bytes(rt: &mut Rt, text: Gc<Str>, format: ByteEncode) -> PyResult<Value> {
    if matches!(format, ByteEncode::Utf8)
        && let Some(units) = string::narrow_units(&text).filter(|_| string::is_ascii(text))
    {
        let class = kind_class(rt, ElemKind::U8)?;
        if let Some(made) = alloc_u8_filled(rt, class, units.len(), |out| out.copy_from_slice(units))? {
            return Ok(made);
        }
    }
    let bytes = match format {
        ByteEncode::Utf8 => utf8_of(rt, text)?,
        ByteEncode::Latin1 => latin1_bytes(text),
        ByteEncode::Utf16 => utf16le_bytes(text),
        ByteEncode::Base64 => base64_bytes(text),
        ByteEncode::Hex => hex_bytes(text),
    };
    uint8_from_vec(rt, bytes)
}

/// The UTF-16 code units of a JS string.
pub(super) fn utf16_units(text: Gc<Str>) -> impl Iterator<Item = u16> {
    string::code_points(text).flat_map(|point| {
        if point > 0xFFFF {
            let offset = point - 0x1_0000;
            [Some((0xD800 + (offset >> 10)) as u16), Some((0xDC00 + (offset & 0x3FF)) as u16)]
        } else {
            [Some(point as u16), None]
        }
    }).flatten()
}

/// Node's `latin1` (and `ascii`) encoding: the low byte of each UTF-16 unit.
fn latin1_bytes(text: Gc<Str>) -> Vec<u8> {
    match string::narrow_units(&text) {
        Some(units) => units.to_vec(),
        None => utf16_units(text).map(|unit| unit as u8).collect(),
    }
}

/// The UTF-16LE bytes of a JS string (lone surrogates kept).
fn utf16le_bytes(text: Gc<Str>) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(string::utf16_len(text) * 2);
    for unit in utf16_units(text) {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// Node's `ucs2` decoding: little-endian units, an odd trailing byte ignored, lone
/// surrogates kept.
fn utf16le_text(rt: &mut Rt, bytes: &[u8]) -> PyResult<Value> {
    let units: Vec<u16> = bytes.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
    from_utf16(rt, &units)
}

/// The UTF-16 code units of `bytes` (a trailing odd byte left out).
fn utf16_units_of(bytes: &[u8], little: bool) -> Vec<u16> {
    bytes
        .chunks_exact(2)
        .map(|pair| if little { u16::from_le_bytes([pair[0], pair[1]]) } else { u16::from_be_bytes([pair[0], pair[1]]) })
        .collect()
}

/// Replaces every unpaired surrogate of `units` with U+FFFD; whether there was one.
fn replace_lone_surrogates(units: &mut [u16]) -> bool {
    let mut replaced = false;
    let mut index = 0;
    while index < units.len() {
        let unit = units[index];
        if (0xD800..0xDC00).contains(&unit) && units.get(index + 1).is_some_and(|low| (0xDC00..0xE000).contains(low)) {
            index += 2;
            continue;
        }
        if (0xD800..0xE000).contains(&unit) {
            units[index] = 0xFFFD;
            replaced = true;
        }
        index += 1;
    }
    replaced
}

/// The string of windows-1252 `bytes`.
fn windows1252_text(rt: &mut Rt, bytes: &[u8]) -> PyResult<Value> {
    if !bytes.iter().any(|byte| (0x80..=0x9F).contains(byte)) {
        return string::from_latin1(rt, bytes);
    }
    let points: Vec<u32> = bytes
        .iter()
        .map(|&byte| if (0x80..=0x9F).contains(&byte) { WINDOWS_1252[usize::from(byte - 0x80)] } else { u32::from(byte) })
        .collect();
    string::from_code_points(rt, &points)
}

/// The 6-bit value of each Latin-1 unit in either base64 alphabet; 64 for `=`, 255 for
/// every other unit.
const SEXTETS: [u8; 256] = {
    let mut table = [255_u8; 256];
    let mut index = 0;
    while index < 64 {
        table[b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"[index] as usize] = index as u8;
        index += 1;
    }
    table[b'-' as usize] = 62;
    table[b'_' as usize] = 63;
    table[b'=' as usize] = 64;
    table
};

/// [`decode_base64`]'s bytes: whole groups of four digits decode at once, anything else
/// (a skipped character, the end) goes through the digit-by-digit packer.
pub(super) fn base64_bytes(text: Gc<Str>) -> Vec<u8> {
    let Some(units) = string::narrow_units(&text) else {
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
        return out;
    };
    let mut out = Vec::with_capacity(units.len() / 4 * 3 + 3);
    let mut at = 0;
    while let Some(group) = units.get(at..at + 4) {
        let [a, b, c, d] = [0, 1, 2, 3].map(|index| SEXTETS[usize::from(group[index])]);
        if (a | b | c | d) >= 64 {
            break;
        }
        let word = (u32::from(a) << 18) | (u32::from(b) << 12) | (u32::from(c) << 6) | u32::from(d);
        out.extend_from_slice(&word.to_be_bytes()[1..]);
        at += 4;
    }
    let mut sextets = Sextets::default();
    for &unit in &units[at..] {
        match SEXTETS[usize::from(unit)] {
            64 => break,
            255 => {}
            value => {
                if let Some(byte) = sextets.push(u32::from(value)) {
                    out.push(byte);
                }
            }
        }
    }
    out
}

/// [`decode_hex`]'s bytes.
pub(super) fn hex_bytes(text: Gc<Str>) -> Vec<u8> {
    let digit = |point: u32| char::from_u32(point).and_then(|c| c.to_digit(16));
    let mut out = Vec::with_capacity(string::len(text) / 2);
    if let Some(units) = string::narrow_units(&text) {
        for pair in units.chunks_exact(2) {
            let (Some(high), Some(low)) = (digit(u32::from(pair[0])), digit(u32::from(pair[1]))) else { break };
            out.push(((high << 4) | low) as u8);
        }
        return out;
    }
    let mut points = string::code_points(text);
    while let (Some(high), Some(low)) = (points.next(), points.next()) {
        let (Some(high), Some(low)) = (digit(high), digit(low)) else {
            break;
        };
        out.push(((high << 4) | low) as u8);
    }
    out
}

// ---------------------------------------------------------------------------------------
// Node `Buffer` and `TextDecoder` fast paths: one call for a whole operation in the common
// case; `undefined` asks the TypeScript caller to take its general path (another argument
// type, an unknown encoding, an error to raise).
// ---------------------------------------------------------------------------------------

/// A Node `Buffer` encoding.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NodeEncoding {
    /// `utf8`, `utf-8`.
    Utf8,
    /// `ucs2`, `ucs-2`, `utf16le`, `utf-16le`.
    Utf16le,
    /// `latin1`, `binary`.
    Latin1,
    /// `ascii`.
    Ascii,
    /// `hex`.
    Hex,
    /// `base64`.
    Base64,
    /// `base64url`.
    Base64url,
}

impl NodeEncoding {
    /// Node's `normalizeEncoding` of a string, case-insensitively; `None` when unknown
    /// (the empty string included).
    pub fn of(text: Gc<Str>) -> Option<Self> {
        let units = string::narrow_units(&text)?;
        // The names as programs usually spell them, without a lowered copy.
        match units {
            b"utf8" => return Some(Self::Utf8),
            b"base64" => return Some(Self::Base64),
            b"hex" => return Some(Self::Hex),
            b"latin1" => return Some(Self::Latin1),
            _ => {}
        }
        let mut lower = [0_u8; 9];
        lower.get_mut(..units.len())?.iter_mut().zip(units).for_each(|(out, unit)| *out = unit.to_ascii_lowercase());
        Some(match &lower[..units.len()] {
            b"utf8" | b"utf-8" => Self::Utf8,
            b"ucs2" | b"ucs-2" | b"utf16le" | b"utf-16le" => Self::Utf16le,
            b"latin1" | b"binary" => Self::Latin1,
            b"ascii" => Self::Ascii,
            b"hex" => Self::Hex,
            b"base64" => Self::Base64,
            b"base64url" => Self::Base64url,
            _ => return None,
        })
    }

    /// Node's `byteLength` of `text` in this encoding (`encodingOps[encoding].byteLength`,
    /// `Buffer.byteLength`): exact for UTF-8, UTF-16 and the one-byte encodings; for `hex`
    /// and the base64 alphabets the bound node's decoders write at most.
    pub fn byte_length(self, text: Gc<Str>) -> usize {
        let units = string::utf16_len(text);
        match self {
            Self::Utf8 => string::utf8_length(text),
            Self::Utf16le => units * 2,
            Self::Latin1 | Self::Ascii => units,
            Self::Hex => units >> 1,
            Self::Base64 | Self::Base64url => {
                let mut tail = utf16_units(text).skip(units.saturating_sub(2));
                let (first, second) = (tail.next(), tail.next());
                let (before_last, last) = if units >= 2 { (first, second) } else { (None, first) };
                base64_length(units, last, before_last)
            }
        }
    }

    /// The byte length of `text` in this encoding when it is known without encoding: UTF-8
    /// of an ASCII string, `latin1`/`ascii` and UTF-16. `None` for the others.
    fn fixed_length(self, text: Gc<Str>) -> Option<usize> {
        match self {
            Self::Utf8 if string::is_ascii(text) => Some(string::len(text)),
            Self::Latin1 | Self::Ascii => Some(string::utf16_len(text)),
            Self::Utf16le => string::utf16_len(text).checked_mul(2),
            _ => None,
        }
    }

    /// Writes the bytes of `text` in this encoding into `out`, as long as
    /// [`Self::fixed_length`] says.
    fn encode_fixed(self, text: Gc<Str>, out: &mut [u8]) {
        let narrow = string::narrow_units(&text);
        if self != Self::Utf16le {
            // UTF-8 of ASCII, `latin1`, `ascii`: the low byte of each UTF-16 unit.
            match narrow {
                Some(units) => out.copy_from_slice(units),
                None => {
                    for (slot, unit) in out.iter_mut().zip(utf16_units(text)) {
                        *slot = unit as u8;
                    }
                }
            }
            return;
        }
        let pairs = out.as_chunks_mut::<2>().0;
        if let Some(units) = narrow {
            for (pair, &unit) in pairs.iter_mut().zip(units) {
                *pair = [unit, 0];
            }
        } else if let Some(units) = string::ucs2_units(&text) {
            for (pair, &unit) in pairs.iter_mut().zip(units) {
                *pair = unit.to_le_bytes();
            }
        } else {
            for (pair, unit) in pairs.iter_mut().zip(utf16_units(text)) {
                *pair = unit.to_le_bytes();
            }
        }
    }

    /// The bytes of `text` in this encoding (Node's `Buffer.from(text, encoding)`).
    fn encode(self, rt: &mut Rt, text: Gc<Str>) -> PyResult<Vec<u8>> {
        Ok(match self {
            Self::Utf8 => utf8_of(rt, text)?,
            Self::Utf16le => utf16le_bytes(text),
            Self::Latin1 | Self::Ascii => latin1_bytes(text),
            Self::Hex => hex_bytes(text),
            Self::Base64 | Self::Base64url => base64_bytes(text),
        })
    }

    /// The string `bytes` decode to (Node's `buf.toString(encoding)`).
    ///
    /// # Errors
    /// Allocation failures.
    pub fn decode(self, rt: &mut Rt, bytes: &[u8]) -> PyResult<Value> {
        match self {
            Self::Utf8 => utf8_text(rt, bytes, false),
            Self::Utf16le => utf16le_text(rt, bytes),
            Self::Latin1 => string::from_latin1(rt, bytes),
            Self::Ascii if bytes.is_ascii() => string::from_latin1(rt, bytes),
            Self::Ascii => {
                let masked: Vec<u8> = bytes.iter().map(|&byte| byte & 0x7F).collect();
                string::from_latin1(rt, &masked)
            }
            Self::Hex => lower_hex(rt, bytes),
            Self::Base64 => base64_string(rt, bytes, false, true),
            Self::Base64url => base64_string(rt, bytes, true, false),
        }
    }
}

/// Node's `base64ByteLength` of UTF-16 `units` units ending in `last` and `before_last`.
fn base64_length(mut units: usize, last: Option<u16>, before_last: Option<u16>) -> usize {
    if last == Some(u16::from(b'=')) {
        units -= 1;
        if units > 1 && before_last == Some(u16::from(b'=')) {
            units -= 1;
        }
    }
    (units * 3) >> 2
}

/// `node:buffer`'s `FastBuffer` class (every `Buffer`'s), or `None` before it is defined.
pub(super) fn fast_buffer_class(rt: &mut Rt) -> Option<Gc<objects::typeobj::Type>> {
    super::type_rt(rt, &super::NODE_BUFFER)
        .filter(|class| class.base.get() == super::type_rt(rt, &super::JS_TYPED_ARRAY_KINDS[ElemKind::U8 as usize]))
}

/// An exact `Buffer` holding `bytes` in storage of its own (inline when short), as node's
/// native code makes one (a digest, random bytes; never from the pool), or `None` before
/// `node:buffer` defined the class.
///
/// # Errors
/// Allocation failures.
pub fn node_buffer_from_vec(rt: &mut Rt, bytes: Vec<u8>) -> PyResult<Option<Value>> {
    let Some(class) = fast_buffer_class(rt) else { return Ok(None) };
    uint8_of_class(rt, class, bytes).map(Some)
}

/// A Number argument, or `None` when absent (`undefined`); the outer `None` for any other
/// value, which only the general path converts.
fn number_or_absent(value: Value) -> Option<Option<f64>> {
    if value.is_undefined() {
        Some(None)
    } else if value.is_int() {
        Some(Some(value.as_int() as f64))
    } else if value.is_float() {
        Some(Some(value.as_f64()))
    } else {
        None
    }
}

/// `bufferToString(buf, encoding, start, end)`: Node's `Buffer.prototype.toString` for a
/// `Uint8Array` receiver, `undefined` or a known encoding name and Number (or absent)
/// bounds; `undefined` otherwise. Bounds follow Node: `start <= 0` is 0, `start >= length`
/// is empty, else truncated (NaN 0); `end` absent or past the length is the length.
pub(super) fn buffer_to_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let source = arg(args, 0);
    let encoding = match Gc::<Str>::exact(arg(args, 1)) {
        Some(name) => NodeEncoding::of(name),
        None => arg(args, 1).is_undefined().then_some(NodeEncoding::Utf8),
    };
    let (Some(encoding), Some(start), Some(end)) =
        (encoding, number_or_absent(arg(args, 2)), number_or_absent(arg(args, 3)))
    else {
        return Ok(Value::UNDEFINED);
    };
    let Some(array) = typed_array(&source).filter(|array| array.kind() == ElemKind::U8) else {
        return Ok(Value::UNDEFINED);
    };
    let length = array.length() as f64;
    let truncated = |number: f64| if number.is_nan() { 0.0 } else { number.trunc() };
    let start = match start {
        Some(start) if start <= 0.0 => 0.0,
        Some(start) if start >= length => return string::from_latin1(rt, b""),
        Some(start) => truncated(start),
        None => 0.0,
    };
    let end = match end {
        Some(end) if end > length => length,
        Some(end) => truncated(end),
        None => length,
    };
    if end <= start {
        return string::from_latin1(rt, b"");
    }
    with_source(rt, source, |rt, bytes| {
        let end = (end as usize).min(bytes.len());
        encoding.decode(rt, &bytes[(start as usize).min(end)..end])
    })
}

/// `bufferFromString(text, encoding)`: Node's `Buffer.from(text, encoding)`, an exact
/// `Buffer`; an `encoding` that is no string or is empty means UTF-8. `undefined` for an
/// unknown encoding or before the class exists.
pub(super) fn buffer_from_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_arg(rt, args, 0)?;
    let encoding = match Gc::<Str>::exact(arg(args, 1)).filter(|name| string::len(*name) != 0) {
        Some(name) => match NodeEncoding::of(name) {
            Some(encoding) => encoding,
            None => return Ok(Value::UNDEFINED),
        },
        None => NodeEncoding::Utf8,
    };
    let units = string::utf16_len(text);
    if units == 0 {
        // Node's `new FastBuffer()`, of its own.
        return Ok(node_buffer_filled(rt, 0, None, |_| {})?.unwrap_or(Value::UNDEFINED));
    }
    let Some(threshold) = super::node_pool::threshold(rt)? else { return Ok(Value::UNDEFINED) };
    // Node's `fromStringFast`: pooled while both the string's length and the room it reserves
    // stay under the threshold. The room is 4 bytes a unit, or the encoding's `byteLength`
    // (which bounds what is written) once that estimate reaches the threshold.
    let reserve = if units < threshold {
        let estimate = units.saturating_mul(4);
        Some(if estimate < threshold { estimate } else { encoding.byte_length(text) }).filter(|&room| room < threshold)
    } else {
        None
    };
    if let Some(length) = encoding.fixed_length(text) {
        // Written straight into the buffer's storage.
        let made = node_buffer_filled(rt, length, reserve, |out| encoding.encode_fixed(text, out))?;
        return Ok(made.unwrap_or(Value::UNDEFINED));
    }
    let bytes = encoding.encode(rt, text)?;
    let made = match reserve {
        Some(room) => {
            let length = bytes.len().min(room);
            node_buffer_filled(rt, length, Some(room), |out| out.copy_from_slice(&bytes[..length]))?
        }
        // Node's `createFromString`: a buffer of the encoding's `byteLength`, viewed over the
        // bytes actually written when they are fewer.
        None => node_buffer_sized(rt, encoding.byte_length(text), &bytes)?,
    };
    Ok(made.unwrap_or(Value::UNDEFINED))
}

/// `bufferFromExport(value)`: a `Buffer` copying the bytes of a C-contiguous Python buffer
/// exporter (`bytes`, `bytearray`, a `memoryview`), which `Buffer.from` takes as the byte
/// sequence it is; from the pool when short, as node's `fromArrayLike` copies. `undefined`
/// for JS values and other Python objects.
///
/// # Errors
/// A `BufferError` for a non-contiguous export; what reading `Buffer.poolSize` throws.
fn buffer_from_export(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    if js_bytes(&value).is_some() || rt.type_of(value).buffer_ops().is_none() {
        return Ok(Value::UNDEFINED);
    }
    let bytes = with_source(rt, value, |_, bytes| Ok(bytes.to_vec()))?;
    let length = bytes.len();
    let pool = match super::node_pool::threshold(rt)? {
        Some(threshold) if length != 0 && length < threshold => Some(length),
        _ => None,
    };
    Ok(node_buffer_filled(rt, length, pool, |out| out.copy_from_slice(&bytes))?.unwrap_or(Value::UNDEFINED))
}

/// A `node:buffer` `Buffer` (a `FastBuffer`) of `length` bytes, which `fill` writes: sliced
/// from the pool with room for `pool` bytes when given ([`super::node_pool::pooled_plan`]),
/// else in storage of its own (inline when short). `None` before `node:buffer` is loaded or
/// when the allocator refuses the bytes (the general path reports that).
///
/// # Errors
/// What reading `Buffer.poolSize` throws; allocation failures of the view.
pub(super) fn node_buffer_filled(
    rt: &mut Rt,
    length: usize,
    pool: Option<usize>,
    fill: impl FnOnce(&mut [u8]),
) -> PyResult<Option<Value>> {
    let Some(class) = fast_buffer_class(rt) else { return Ok(None) };
    let mut fill = Some(fill);
    if let Some(room) = pool
        && let Some(plan) =
            super::node_pool::pooled_plan(rt, length, room, 1, |out| (fill.take().expect("one fill"))(out))?
    {
        return alloc_typed_array(rt, class, ElemKind::U8, plan).map(Some);
    }
    let fill = fill.expect("an unused fill");
    alloc_u8_filled(rt, class, length, fill)
}

/// A `node:buffer` `Buffer` over the first `capacity` (or fewer) of `bytes`, in an
/// `ArrayBuffer` of its own of `capacity` bytes: node's `createFromString`, whose buffer has
/// the encoding's `byteLength` even where decoding wrote fewer bytes. `None` before
/// `node:buffer` is loaded or when the allocator refuses the bytes.
///
/// # Errors
/// Allocation failures of the view.
fn node_buffer_sized(rt: &mut Rt, capacity: usize, bytes: &[u8]) -> PyResult<Option<Value>> {
    let length = bytes.len().min(capacity);
    if length == capacity {
        return node_buffer_filled(rt, length, None, |out| out.copy_from_slice(&bytes[..length]));
    }
    let Some(class) = fast_buffer_class(rt) else { return Ok(None) };
    let Some((buffer, cell)) = super::try_owned_buffer(rt, false, capacity, None)? else { return Ok(None) };
    // SAFETY: the fresh buffer's cell holds `capacity >= length` writable bytes no view lends.
    unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), cell.data(), length) };
    let plan = ViewPlan {
        buffer,
        cell,
        byte_offset: 0,
        length: Some(length),
        readonly: false,
    };
    alloc_typed_array(rt, class, ElemKind::U8, plan).map(Some)
}

/// `TextDecoder` modes for [`decode_whole`]: the encoding in the low two bits, then flags.
const DECODE_UTF8: i64 = 0;
const DECODE_UTF16LE: i64 = 1;
const DECODE_WINDOWS_1252: i64 = 3;
const DECODE_FATAL: i64 = 4;
const DECODE_IGNORE_BOM: i64 = 8;

/// `decodeWhole(input, mode)`: a whole, non-streaming `TextDecoder.decode` of an
/// `ArrayBuffer`, `SharedArrayBuffer` or view in any `mode`, with a leading BOM stripped
/// unless the mode ignores it (windows-1252 has none). Malformed input decodes to U+FFFD;
/// under `fatal` it answers `undefined`, as for other inputs, and the caller raises.
fn decode_whole(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let input = arg(args, 0);
    let mode = arg(args, 1);
    if !mode.is_int() {
        return Ok(Value::UNDEFINED);
    }
    let mode = mode.as_int();
    let encoding = mode & 3;
    let Some(span) = js_bytes(&input) else { return Ok(Value::UNDEFINED) };
    let Some((cell, data, length, _)) = span else { return string::from_latin1(rt, b"") };
    // SAFETY: the span is live; `input` (a rooted argument) and `cell` keep it alive, and
    // nothing below runs guest code or writes buffer storage.
    let mut bytes = unsafe { slice::from_raw_parts(data, length) };
    let result = if encoding == DECODE_WINDOWS_1252 {
        windows1252_text(rt, bytes)
    } else if encoding != DECODE_UTF8 {
        let mut units = utf16_units_of(bytes, encoding == DECODE_UTF16LE);
        let odd = bytes.len() % 2 == 1;
        if (replace_lone_surrogates(&mut units) || odd) && mode & DECODE_FATAL != 0 {
            return Ok(Value::UNDEFINED);
        }
        if odd {
            units.push(0xFFFD);
        }
        let start = usize::from(mode & DECODE_IGNORE_BOM == 0 && units.first() == Some(&0xFEFF));
        from_utf16(rt, &units[start..])
    } else {
        if mode & DECODE_IGNORE_BOM == 0 && bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
            bytes = &bytes[3..];
        }
        if bytes.is_ascii() {
            // SAFETY: all bytes are ASCII.
            unsafe { string::from_ascii_unchecked(rt, bytes) }
        } else {
            match string::decode_utf8(rt, bytes, false)? {
                Some((text, _)) => Ok(text),
                None if mode & DECODE_FATAL != 0 => Ok(Value::UNDEFINED),
                None => string::from_str(rt, &String::from_utf8_lossy(bytes)),
            }
        }
    };
    drop(cell);
    result
}

fn decode_source(rt: &mut Rt, args: &[Value], format: ByteDecode, flags: i64) -> PyResult<Value> {
    let range = Range::of(rt, arg(args, 1), arg(args, 2))?;
    with_codec_source(rt, arg(args, 0), |rt, bytes| decode_bytes(rt, bytes, range.start, range.end, format, flags))
}

/// Converts the clamped byte interval to a string, without coercion or buffer accessors.
#[inline]
pub fn decode_bytes(rt: &mut Rt, bytes: &[u8], start: i64, end: i64, format: ByteDecode, flags: i64) -> PyResult<Value> {
    let (start, end) = (Range { start, end }).clamp(bytes.len());
    let bytes = &bytes[start..end];
    match format {
        ByteDecode::Utf8 => {
            let bytes = if flags & 2 != 0 { bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes) } else { bytes };
            utf8_text(rt, bytes, flags & 1 != 0)
        }
        ByteDecode::Latin1 => string::from_latin1(rt, bytes),
        ByteDecode::Ascii => {
            if bytes.is_ascii() {
                // SAFETY: all bytes are ASCII.
                return unsafe { string::from_ascii_unchecked(rt, bytes) };
            }
            // SAFETY: the closure fills every slot, and masks each byte to ASCII.
            unsafe {
                string::from_latin1_fill(rt, bytes.len(), |out| {
                    for (slot, &byte) in out.iter_mut().zip(bytes) {
                        slot.write(byte & 0x7f);
                    }
                    true
                })
            }
        }
        ByteDecode::Windows1252 => {
            if !bytes.iter().any(|byte| (0x80..=0x9F).contains(byte)) {
                return string::from_latin1(rt, bytes);
            }
            let points: Vec<u32> = bytes.iter().map(|&byte| {
                if (0x80..=0x9F).contains(&byte) { WINDOWS_1252[usize::from(byte - 0x80)] } else { u32::from(byte) }
            }).collect();
            string::from_code_points(rt, &points)
        }
        ByteDecode::Utf16Le | ByteDecode::Utf16Be => {
            decode_utf16_bytes(rt, bytes, matches!(format, ByteDecode::Utf16Le), flags & 1 != 0)
        }
        ByteDecode::Base64 => base64_string(rt, bytes, flags & 1 != 0, flags & 1 == 0),
        ByteDecode::Hex => lower_hex(rt, bytes),
    }
}

// ---------------------------------------------------------------------------------------
// Comparison, search, fill and copy.
// ---------------------------------------------------------------------------------------

fn with_codec_pair<R>(
    rt: &mut Rt, left: Value, right: Value, body: impl FnOnce(&[u8], &[u8]) -> R,
) -> PyResult<R> {
    let finish = |a, na, b, nb| {
        // SAFETY: both spans are live during the callback, which cannot run guest code.
        // Defer creating either shared slice until all exporter calls have finished.
        Ok(unsafe { body(slice::from_raw_parts(a, na), slice::from_raw_parts(b, nb)) })
    };
    if js_bytes(&left).is_some() && js_bytes(&right).is_none() {
        // Python's `__buffer__` may run guest code that promotes or detaches a JS view.
        with_span(rt, right, true, |rt, b, nb| with_span(rt, left, true, |_, a, na| finish(a, na, b, nb)))
    } else {
        with_span(rt, left, true, |rt, a, na| with_span(rt, right, true, |_, b, nb| finish(a, na, b, nb)))
    }
}

fn compare(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    with_codec_pair(rt, arg(args, 0), arg(args, 1), |left, right| int_value(compare_bytes(left, right)))
}

/// Bytewise lexicographic order, normalized to -1, 0, or 1.
#[inline]
pub fn compare_bytes(left: &[u8], right: &[u8]) -> i64 {
    match left.cmp(right) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

fn index_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    search(rt, args, false)
}

fn last_index_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    search(rt, args, true)
}

fn search(rt: &mut Rt, args: &[Value], reverse: bool) -> PyResult<Value> {
    let needle = arg(args, 1);
    let from = offset(rt, arg(args, 2), if reverse { i64::MAX } else { 0 })?;
    let hay = arg(args, 0);
    if matches!(js_bytes(&hay), Some(None)) {
        return Ok(int_value(-1));
    }
    if let Some(text) = Gc::<Str>::downcast(needle) {
        return with_source(rt, hay, |rt, hay| search_text(rt, hay, text, from, reverse).map(int_value));
    }
    with_codec_pair(rt, hay, needle, |hay, needle| int_value(search_bytes(hay, needle, from, reverse)))
}

/// The byte index of the first/last occurrence, or -1. Negative offsets count from the end.
#[inline]
pub fn search_bytes(hay: &[u8], needle: &[u8], from: i64, reverse: bool) -> i64 {
    let len = hay.len() as i64;
    let at = if from < 0 { len + from } else { from.min(len) };
    if reverse {
        if at < 0 {
            return -1;
        }
        if needle.is_empty() {
            return at;
        }
        let end = (at as usize).saturating_add(needle.len()).min(hay.len());
        xutf::rfind::<xutf::Utf8>(&hay[..end], needle).map_or(-1, |at| at as i64)
    } else {
        let at = at.max(0) as usize;
        if needle.is_empty() {
            return at as i64;
        }
        xutf::find::<xutf::Utf8>(&hay[at..], needle).map_or(-1, |found| (at + found) as i64)
    }
}

/// Searches for the UTF-8 representation of a string, borrowing ASCII directly and using
/// stack storage for short non-ASCII needles.
#[inline]
pub fn search_text(rt: &mut Rt, hay: &[u8], text: Gc<Str>, from: i64, reverse: bool) -> PyResult<i64> {
    if let Some(ascii) = string::narrow_units(&text).filter(|_| string::is_ascii(text)) {
        return Ok(search_bytes(hay, ascii, from, reverse));
    }
    // A code point takes at most four bytes. A larger needle uses the exact-size encoder.
    let mut scratch = [0; 128];
    if string::len(text) <= scratch.len() / 4 {
        let mut length = 0;
        for (c, _) in scalars(text) {
            length += c.encode_utf8(&mut scratch[length..]).len();
        }
        return Ok(search_bytes(hay, &scratch[..length], from, reverse));
    }
    Ok(search_bytes(hay, &utf8_of(rt, text)?, from, reverse))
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
        // SAFETY: the cells keep both spans pinned; the destination is writable.
        unsafe { fill_bytes(data, length, pattern, pattern_length, range.start, range.end) };
        drop(cell);
        Ok(())
    })?;
    Ok(destination)
}

/// Repeats `pattern` across the clamped destination interval, allowing aliasing.
///
/// # Safety
/// The destination is writable for `length` bytes and `pattern` readable for `pattern_length`.
#[inline]
pub unsafe fn fill_bytes(data: *mut u8, length: usize, pattern: *const u8, pattern_length: usize, start: i64, end: i64) {
    let (start, end) = (Range { start, end }).clamp(length);
    if pattern_length == 0 || start == end {
        return;
    }
    let region = end - start;
    let first = pattern_length.min(region);
    // SAFETY: the first copy allows overlap. The rest copies disjoint pieces from the filled
    // prefix, doubling its length each time and preserving the pattern's phase.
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
}

fn copy_bytes(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let destination = arg(args, 0);
    let target_start = offset(rt, arg(args, 1), 0)?;
    let range = Range::of(rt, arg(args, 3), arg(args, 4))?;
    with_span(rt, arg(args, 2), true, |rt, source, source_length| {
        let Some((cell, data, length)) = target_or_detached(rt, destination)? else {
            return Ok(int_value(0));
        };
        let at = (target_start.max(0) as u64).min(length as u64) as usize;
        // SAFETY: both spans are live during the call, and the destination is writable.
        let count = unsafe { copy_span(data.add(at), length - at, source, source_length, range.start, range.end) };
        drop(cell);
        Ok(int_value(count))
    })
}

/// Copies a clamped source interval into the remaining destination, allowing overlap.
///
/// # Safety
/// The destination is writable for `remaining` bytes and `source` readable for `length`.
#[inline]
pub unsafe fn copy_span(data: *mut u8, remaining: usize, source: *const u8, length: usize, start: i64, end: i64) -> i64 {
    let (from, to) = (Range { start, end }).clamp(length);
    let count = (to - from).min(remaining);
    // SAFETY: both ranges lie inside their spans, and `copy` allows them to overlap.
    unsafe { ptr::copy(source.add(from), data, count) };
    count as i64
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
    let values = [int_value(read as i64), int_value(written as i64)];
    // The common result: the template exists and the heap grants the object without
    // collecting (the values are numbers), so nothing needs rooting.
    if let Some(template) = Gc::<dict::FrozenDict>::downcast(crate::js_runtime::state_rt(rt, &READ_WRITTEN_TEMPLATE))
        && let Some(result) = dict::try_literal_pair(rt, template, values)
    {
        return Ok(result);
    }
    let mut template = crate::js_runtime::state_rt(rt, &READ_WRITTEN_TEMPLATE);
    if template.is_unbound() {
        let keys = [name(rt, "read")?, name(rt, "written")?];
        template = dict::literal_template(rt, keys.into_iter())?;
        crate::js_runtime::vm_of(rt).set_state(&READ_WRITTEN_TEMPLATE, template);
    }
    let template = Gc::<dict::FrozenDict>::downcast(template).expect("read/written template");
    dict::from_literal_template(rt, template, &values)
}

/// The frozen keys of every native `{ read, written }` result in this interpreter.
static READ_WRITTEN_TEMPLATE: crate::registry::StateKey = crate::registry::StateKey::new("js.encodeInto.template");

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
