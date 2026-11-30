//! `zlib`: DEFLATE compression and decompression over the system libz (ADR 0086).
//!
//! It has the CPython 3.15 module API (functions, `Compress`/`Decompress` objects,
//! `_ZlibDecompressor`, constants and `zlib.error` messages).
//!
//! A port of CPython 3.15's `Modules/zlibmodule.c`: the same libz calls with the same flush
//! modes in the same order, so compressed bytes, error messages and streaming state match
//! CPython linked against the same libz.

use core::cell::RefCell;
use core::ffi::{CStr, c_char, c_int, c_uint, c_ulong, c_void};
use core::{mem, ptr};

use abi::Value;
use gc::Tracer;
use libc::off_t;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, LeafArg, MethodDef, NativeFn, PyResult, Raised, Rt, SigEffects, Type,
    TypeFlags, buffer, bytes, int, intern, native, string,
};
use vm::{TypeKey, VmThread};

use super::compression::Output;
use super::clinic::{self, Signature};
use super::release::{self, Detached, HeldBytes, NativeMutex};

/// Registry identity of `zlib.error`.
pub static ERROR_TYPE: TypeKey = TypeKey::new("zlib.error");
/// Registry identity of `zlib.Compress`.
pub static COMPRESS_TYPE: TypeKey = TypeKey::new("zlib.Compress");
/// Registry identity of `zlib.Decompress`.
pub static DECOMPRESS_TYPE: TypeKey = TypeKey::new("zlib.Decompress");
/// Registry identity of `zlib._ZlibDecompressor`.
pub static ZLIB_DECOMPRESSOR_TYPE: TypeKey = TypeKey::new("zlib._ZlibDecompressor");

// ---- libz ----

/// `z_stream` of `zlib.h` (zlib 1.2 and later; libz checks its size at initialization).
#[repr(C)]
struct ZStream {
    next_in: *const u8,
    avail_in: c_uint,
    total_in: c_ulong,
    next_out: *mut u8,
    avail_out: c_uint,
    total_out: c_ulong,
    msg: *const c_char,
    state: *mut c_void,
    zalloc: Option<unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> *mut c_void>,
    zfree: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    opaque: *mut c_void,
    data_type: c_int,
    adler: c_ulong,
    reserved: c_ulong,
}

impl ZStream {
    /// A stream with libz's default allocator, boxed so its address stays fixed (libz's
    /// state points back at it).
    fn boxed() -> Box<Self> {
        Box::new(Self {
            next_in: ptr::null(),
            avail_in: 0,
            total_in: 0,
            next_out: ptr::null_mut(),
            avail_out: 0,
            total_out: 0,
            msg: ptr::null(),
            state: ptr::null_mut(),
            zalloc: None,
            zfree: None,
            opaque: ptr::null_mut(),
            data_type: 0,
            adler: 0,
            reserved: 0,
        })
    }
}

/// `sizeof(z_stream)`, passed to the `*Init2_` functions for libz's ABI check.
const STREAM_SIZE: c_int = size_of::<ZStream>() as c_int;

const Z_NO_FLUSH: c_int = 0;
const Z_PARTIAL_FLUSH: c_int = 1;
const Z_SYNC_FLUSH: c_int = 2;
const Z_FULL_FLUSH: c_int = 3;
const Z_FINISH: c_int = 4;
const Z_BLOCK: c_int = 5;
const Z_TREES: c_int = 6;

const Z_OK: c_int = 0;
const Z_STREAM_END: c_int = 1;
const Z_NEED_DICT: c_int = 2;
const Z_STREAM_ERROR: c_int = -2;
const Z_DATA_ERROR: c_int = -3;
const Z_MEM_ERROR: c_int = -4;
const Z_BUF_ERROR: c_int = -5;
const Z_VERSION_ERROR: c_int = -6;

const Z_FILTERED: c_int = 1;
const Z_HUFFMAN_ONLY: c_int = 2;
const Z_RLE: c_int = 3;
const Z_FIXED: c_int = 4;
const Z_DEFAULT_STRATEGY: c_int = 0;
const Z_DEFAULT_COMPRESSION: c_int = -1;

const DEFLATED: c_int = 8;
const MAX_WBITS: c_int = 15;
const DEF_MEM_LEVEL: c_int = 8;
const DEF_BUF_SIZE: usize = 16 * 1024;
const DEF_MAX_INITIAL_BUF_SIZE: usize = 16 * 1024 * 1024;

/// `crc32()` input per call: Apple's libz miscomputes larger chunks (CPython gh-105967).
const CRC_CHUNK_SIZE: usize = 0x4000_0000;

/// Input length above which `adler32()`/`crc32()` run with the GIL released (CPython's
/// `1024*5`: smaller inputs do not pay for the release).
const CHECKSUM_RELEASE_SIZE: usize = 5 * 1024;

crate::stdlib::system_library::system_functions! {
    #[link(name = "z")]
    library = "libz", dlopen = x2_dlopen_z, variable = "X2_LIBZ_LIBRARY";
    fn zlibVersion() -> *const c_char;
    fn deflateInit2_(
        strm: *mut ZStream,
        level: c_int,
        method: c_int,
        window_bits: c_int,
        mem_level: c_int,
        strategy: c_int,
        version: *const c_char,
        stream_size: c_int,
    ) -> c_int;
    fn deflate(strm: *mut ZStream, flush: c_int) -> c_int;
    fn deflateEnd(strm: *mut ZStream) -> c_int;
    fn deflateSetDictionary(strm: *mut ZStream, dictionary: *const u8, length: c_uint) -> c_int;
    fn deflateCopy(dest: *mut ZStream, source: *mut ZStream) -> c_int;
    fn inflateInit2_(
        strm: *mut ZStream,
        window_bits: c_int,
        version: *const c_char,
        stream_size: c_int,
    ) -> c_int;
    fn inflate(strm: *mut ZStream, flush: c_int) -> c_int;
    fn inflateEnd(strm: *mut ZStream) -> c_int;
    fn inflateSetDictionary(strm: *mut ZStream, dictionary: *const u8, length: c_uint) -> c_int;
    fn inflateCopy(dest: *mut ZStream, source: *mut ZStream) -> c_int;
    fn adler32(adler: c_ulong, buf: *const u8, len: c_uint) -> c_ulong;
    fn adler32_combine(adler1: c_ulong, adler2: c_ulong, len2: off_t) -> c_ulong;
    fn crc32(crc: c_ulong, buf: *const u8, len: c_uint) -> c_ulong;
    fn crc32_combine(crc1: c_ulong, crc2: c_ulong, len2: off_t) -> c_ulong;
}

/// The version of the libz in use (`zlibVersion()`).
fn library_version() -> String {
    // SAFETY: `zlibVersion` returns a static NUL-terminated string.
    unsafe { CStr::from_ptr(zlibVersion()) }
        .to_string_lossy()
        .into_owned()
}

/// `deflateInit2()` on a fresh boxed stream.
fn deflate_init(
    stream: &mut ZStream,
    level: c_int,
    method: c_int,
    wbits: c_int,
    mem_level: c_int,
    strategy: c_int,
) -> c_int {
    // SAFETY: the stream is fresh, boxed and uses the default allocator; the runtime version
    // and our struct size let libz check the ABI.
    unsafe {
        deflateInit2_(
            stream,
            level,
            method,
            wbits,
            mem_level,
            strategy,
            zlibVersion(),
            STREAM_SIZE,
        )
    }
}

/// `inflateInit2()` on a fresh boxed stream.
fn inflate_init(stream: &mut ZStream, wbits: c_int) -> c_int {
    // SAFETY: as in `deflate_init`.
    unsafe { inflateInit2_(stream, wbits, zlibVersion(), STREAM_SIZE) }
}

/// The base-2 logarithm of the window that `wbits` selects (raw, zlib, gzip or automatic
/// header; 0 takes the window from the stream, at most 15).
const fn window_log(wbits: c_int) -> u32 {
    match wbits.unsigned_abs() & 15 {
        0 => 15,
        log => log,
    }
}

/// The memory libz allocates for a deflate stream (`zlib.h`: `(1 << (windowBits+2)) +
/// (1 << (memLevel+9))`, plus its state record), charged to the collector so that dropped
/// compressors are collected as promptly as CPython frees them.
fn deflate_bytes(wbits: c_int, mem_level: c_int) -> usize {
    let mem_level = mem_level.clamp(1, 9).unsigned_abs();
    (1 << (window_log(wbits) + 2)) + (1 << (mem_level + 9)) + 6 * 1024
}

/// The memory libz allocates for an inflate stream: its window and its state record.
const fn inflate_bytes(wbits: c_int) -> usize {
    (1 << window_log(wbits)) + 7 * 1024
}

/// `deflateEnd()`: frees an initialized stream's state; a stream without state is refused.
fn end_deflate(stream: &mut ZStream) -> c_int {
    // SAFETY: every `ZStream` is either fresh (no state) or initialized by libz, and libz
    // rejects a stream whose state is null.
    unsafe { deflateEnd(stream) }
}

/// `inflateEnd()`, as `end_deflate`.
fn end_inflate(stream: &mut ZStream) -> c_int {
    // SAFETY: as in `end_deflate`.
    unsafe { inflateEnd(stream) }
}

/// CPython's `arrange_input_buffer`: hands libz the next at most `c_uint::MAX` of the
/// `remains` input bytes (`next_in` already points at them).
fn arrange_input(stream: &mut ZStream, remains: &mut usize) {
    let chunk = (*remains).min(c_uint::MAX as usize);
    stream.avail_in = chunk as c_uint;
    *remains -= chunk;
}

/// Points the stream's output at the free part of `output` (at most `c_uint::MAX` bytes:
/// CPython's sliding window); returns the size given.
fn give_window(stream: &mut ZStream, output: &mut Output) -> usize {
    let (next, available) = output.window();
    let available = available.min(c_uint::MAX as usize);
    stream.next_out = next;
    stream.avail_out = available as c_uint;
    available
}

/// Records the bytes libz wrote into the window of `available` bytes `give_window` gave it.
fn take_window(stream: &ZStream, output: &mut Output, available: usize) {
    let written = available - stream.avail_out as usize;
    let left = output.window().1 - written;
    // SAFETY: libz wrote exactly `written` bytes at the start of the window.
    unsafe { output.commit(left) };
}

/// A libz failure, raised once the input buffer is released.
enum Failure {
    /// `zlib.error` with this message.
    Zlib(String),
    /// Another exception class with a fixed message.
    Other(Exc, &'static str),
}

/// CPython's `zlib_error` message for libz result `err` while `action`.
fn zlib_message(stream: &ZStream, err: c_int, action: &str) -> String {
    let detail = if err == Z_VERSION_ERROR {
        Some("library version mismatch".to_owned())
    } else if stream.msg.is_null() {
        match err {
            Z_BUF_ERROR => Some("incomplete or truncated stream".to_owned()),
            Z_STREAM_ERROR => Some("inconsistent stream state".to_owned()),
            Z_DATA_ERROR => Some("invalid input data".to_owned()),
            _ => None,
        }
    } else {
        // SAFETY: libz points `msg` at one of its static NUL-terminated messages.
        let text = unsafe { CStr::from_ptr(stream.msg) }.to_string_lossy();
        Some(text.chars().take(200).collect())
    };
    match detail {
        Some(detail) => format!("Error {err} {action}: {detail}"),
        None => format!("Error {err} {action}"),
    }
}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("zlib initialized")
}

fn error(rt: &mut Rt, message: String) -> Raised {
    let class = registered(rt, &ERROR_TYPE);
    rt.raise_class(class, message)
}

fn raise_failure(rt: &mut Rt, failure: Failure) -> Raised {
    match failure {
        Failure::Zlib(message) => error(rt, message),
        Failure::Other(exc, message) => rt.raise(exc, message),
    }
}

fn finish(rt: &mut Rt, result: Result<Vec<u8>, Failure>) -> PyResult<Value> {
    match result {
        Ok(output) => bytes::from_bytes(rt, &output),
        Err(failure) => Err(raise_failure(rt, failure)),
    }
}

/// Raises the buffer protocol's `TypeError` now when `value` is no bytes-like object, so
/// that it precedes errors in later arguments, as CPython converts arguments in order.
fn require_buffer(rt: &mut Rt, value: Value) -> PyResult<()> {
    if rt.is_exact(value, BuiltinType::Bytes) || buffer::supports(rt, value)? {
        Ok(())
    } else {
        buffer::with_bytes(rt, value, |_| ())
    }
}

/// The first output block of `size` bytes (`PyBytesWriter_Create`'s limits).
fn output_with_size(rt: &mut Rt, size: usize) -> PyResult<Output> {
    if size > isize::MAX as usize - 33 {
        return Err(rt.raise(Exc::OverflowError, "byte string is too large"));
    }
    Output::with_size(size).ok_or_else(|| rt.raise(Exc::MemoryError, objects::ErrArg::Empty))
}

/// `inflateSetDictionary()` with `dictionary` (CPython's `set_inflate_zdict`).
fn set_dictionary(stream: &mut ZStream, dictionary: &[u8]) -> Result<(), Failure> {
    let Ok(length) = c_uint::try_from(dictionary.len()) else {
        return Err(Failure::Other(
            Exc::OverflowError,
            "zdict length does not fit in an unsigned int",
        ));
    };
    // SAFETY: the dictionary is live for the call; libz copies it into its window.
    let err = unsafe { inflateSetDictionary(stream, dictionary.as_ptr(), length) };
    if err == Z_OK {
        Ok(())
    } else {
        Err(Failure::Zlib(zlib_message(
            stream,
            err,
            "while setting zdict",
        )))
    }
}

// ---- module functions ----

/// One libz checksum over `data` from `value`, in calls of at most `chunk` bytes.
fn checksum(
    data: &[u8],
    mut value: c_ulong,
    chunk: usize,
    function: unsafe extern "C" fn(c_ulong, *const u8, c_uint) -> c_ulong,
) -> u32 {
    let mut rest = data;
    while rest.len() > chunk {
        // SAFETY: the first `chunk` bytes of `rest` are live.
        value = unsafe { function(value, rest.as_ptr(), chunk as c_uint) };
        rest = &rest[chunk..];
    }
    // SAFETY: `rest` is live and at most `chunk` (< 2**32) bytes long.
    let value = unsafe { function(value, rest.as_ptr(), rest.len() as c_uint) };
    (value & 0xffff_ffff) as u32
}

/// The CRC-32 of `data` continuing from `crc`, computed by libz (vectorised there).
pub(crate) fn crc32_update(data: &[u8], crc: u32) -> u32 {
    checksum(data, c_ulong::from(crc), CRC_CHUNK_SIZE, crc32)
}

/// [`checksum`] of a held argument, with the GIL released for inputs longer than
/// [`CHECKSUM_RELEASE_SIZE`]; releases `held`.
fn held_checksum(
    rt: &mut Rt,
    held: HeldBytes,
    value: c_ulong,
    chunk: usize,
    function: unsafe extern "C" fn(c_ulong, *const u8, c_uint) -> c_ulong,
) -> u32 {
    let data = held.as_slice();
    let sum = if data.len() > CHECKSUM_RELEASE_SIZE {
        release::released(rt, || checksum(data, value, chunk, function))
    } else {
        checksum(data, value, chunk, function)
    };
    held.release(rt);
    sum
}

static ADLER32: Signature = Signature {
    name: "adler32",
    qualified: "zlib.adler32",
    params: &["data", "value"],
    positional_only: 2,
    positional: 2,
    required: 1,
};

fn adler32_function(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, value] = clinic::bind(rt, &ADLER32, args, names)?;
    require_buffer(rt, data)?;
    let value = clinic::u32_mask(rt, value, 1)?;
    let held = HeldBytes::new(rt, data)?;
    let sum = held_checksum(
        rt,
        held,
        c_ulong::from(value),
        c_uint::MAX as usize,
        adler32,
    );
    int::from_i64(rt, i64::from(sum))
}

static CRC32: Signature = Signature {
    name: "crc32",
    qualified: "zlib.crc32",
    params: &["data", "value"],
    positional_only: 2,
    positional: 2,
    required: 1,
};

fn crc32_function(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, value] = clinic::bind(rt, &CRC32, args, names)?;
    require_buffer(rt, data)?;
    let value = clinic::u32_mask(rt, value, 0)?;
    let held = HeldBytes::new(rt, data)?;
    let sum = held_checksum(rt, held, c_ulong::from(value), CRC_CHUNK_SIZE, crc32);
    int::from_i64(rt, i64::from(sum))
}

/// The `len2` argument of the `*_combine` functions: an exact `int`, a C `ssize_t`, not
/// negative.
fn combine_length(rt: &mut Rt, function: &str, value: Value) -> PyResult<off_t> {
    if !(value.is_int_or_bool() || rt.has_type_flags(value, TypeFlags::INT_SUBCLASS)) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() argument 3 must be int, not {}",
                rt.arg_type_name(value)
            ),
        ));
    }
    let length = clinic::ssize(rt, value, 0)?;
    if length < 0 {
        return Err(rt.raise(Exc::ValueError, "len2 must be non-negative"));
    }
    Ok(length as off_t)
}

static ADLER32_COMBINE: Signature = Signature {
    name: "adler32_combine",
    qualified: "zlib.adler32_combine",
    params: &["adler1", "adler2", "len2"],
    positional_only: 3,
    positional: 3,
    required: 3,
};

fn adler32_combine_function(
    rt: &mut Rt,
    _: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [adler1, adler2, len2] = clinic::bind(rt, &ADLER32_COMBINE, args, names)?;
    let adler1 = clinic::u32_mask(rt, adler1, 0)?;
    let adler2 = clinic::u32_mask(rt, adler2, 0)?;
    let len2 = combine_length(rt, "adler32_combine", len2)?;
    // SAFETY: a pure computation on integers.
    let combined = unsafe { adler32_combine(c_ulong::from(adler1), c_ulong::from(adler2), len2) };
    int::from_i64(rt, (combined & 0xffff_ffff) as i64)
}

static CRC32_COMBINE: Signature = Signature {
    name: "crc32_combine",
    qualified: "zlib.crc32_combine",
    params: &["crc1", "crc2", "len2"],
    positional_only: 3,
    positional: 3,
    required: 3,
};

fn crc32_combine_function(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [crc1, crc2, len2] = clinic::bind(rt, &CRC32_COMBINE, args, names)?;
    let crc1 = clinic::u32_mask(rt, crc1, 0)?;
    let crc2 = clinic::u32_mask(rt, crc2, 0)?;
    let len2 = combine_length(rt, "crc32_combine", len2)?;
    // SAFETY: a pure computation on integers.
    let combined = unsafe { crc32_combine(c_ulong::from(crc1), c_ulong::from(crc2), len2) };
    int::from_i64(rt, (combined & 0xffff_ffff) as i64)
}

static GETATTR: Signature = Signature {
    name: "__getattr__",
    qualified: "zlib.__getattr__",
    params: &["name"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

/// Module `__getattr__`: the deprecated `__version__` (`DeprecationWarning`, then `"1.0"`).
fn module_getattr(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [name] = clinic::bind(rt, &GETATTR, args, names)?;
    if Gc::<string::Str>::downcast(name).is_some_and(|text| text.to_string() == "__version__") {
        rt.warn(
            Exc::DeprecationWarning,
            "'__version__' is deprecated and slated for removal in Python 3.20",
            1,
        )?;
        return string::from_str(rt, "1.0");
    }
    let shown = objects::repr::repr(rt, name)?;
    let shown = Gc::<string::Str>::downcast(shown).expect("repr returns str");
    Err(rt.raise(
        Exc::AttributeError,
        format!("module 'zlib' has no attribute {}", *shown),
    ))
}

static COMPRESS: Signature = Signature {
    name: "compress",
    qualified: "zlib.compress",
    params: &["data", "level", "wbits"],
    positional_only: 1,
    positional: 3,
    required: 1,
};

fn compress(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, level, wbits] = clinic::bind(rt, &COMPRESS, args, names)?;
    require_buffer(rt, data)?;
    let level = clinic::c_int(rt, level, Z_DEFAULT_COMPRESSION)?;
    let wbits = clinic::c_int(rt, wbits, MAX_WBITS)?;
    let held = HeldBytes::new(rt, data)?;
    let input = held.as_slice();
    let result = release::released(rt, || {
        compress_all(input, level, wbits, DEF_MEM_LEVEL, Z_DEFAULT_STRATEGY, Output::new(None))
    });
    held.release(rt);
    finish(rt, result)
}

/// One `deflate()` pass with `Z_FINISH` over all of `data`.
fn compress_all(
    data: &[u8],
    level: c_int,
    wbits: c_int,
    mem_level: c_int,
    strategy: c_int,
    mut output: Output,
) -> Result<Vec<u8>, Failure> {
    let mut stream = ZStream::boxed();
    stream.next_in = data.as_ptr();
    let err = deflate_init(
        &mut stream,
        level,
        DEFLATED,
        wbits,
        mem_level,
        strategy,
    );
    match err {
        Z_OK => {}
        Z_MEM_ERROR => {
            return Err(Failure::Other(
                Exc::MemoryError,
                "Out of memory while compressing data",
            ));
        }
        Z_STREAM_ERROR => return Err(Failure::Zlib("Bad compression level".to_owned())),
        _ => {
            let message = zlib_message(&stream, err, "while compressing data");
            end_deflate(&mut stream);
            return Err(Failure::Zlib(message));
        }
    }
    let mut remains = data.len();
    loop {
        arrange_input(&mut stream, &mut remains);
        let flush = if remains == 0 { Z_FINISH } else { Z_NO_FLUSH };
        loop {
            if output.full() {
                output.grow();
            }
            let available = give_window(&mut stream, &mut output);
            // SAFETY: `next_in`/`avail_in` describe live input and `next_out`/`avail_out`
            // the unwritten window.
            let err = unsafe { deflate(&raw mut *stream, flush) };
            take_window(&stream, &mut output, available);
            if err == Z_STREAM_ERROR {
                let message = zlib_message(&stream, err, "while compressing data");
                end_deflate(&mut stream);
                return Err(Failure::Zlib(message));
            }
            if stream.avail_out != 0 {
                break;
            }
        }
        if flush == Z_FINISH {
            break;
        }
    }
    let err = end_deflate(&mut stream);
    if err == Z_OK {
        Ok(output.finish())
    } else {
        Err(Failure::Zlib(zlib_message(
            &stream,
            err,
            "while finishing compression",
        )))
    }
}

static DECOMPRESS: Signature = Signature {
    name: "decompress",
    qualified: "zlib.decompress",
    params: &["data", "wbits", "bufsize"],
    positional_only: 1,
    positional: 3,
    required: 1,
};

fn decompress(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, wbits, bufsize] = clinic::bind(rt, &DECOMPRESS, args, names)?;
    require_buffer(rt, data)?;
    let wbits = clinic::c_int(rt, wbits, MAX_WBITS)?;
    let bufsize = clinic::ssize(rt, bufsize, DEF_BUF_SIZE as isize)?;
    if bufsize < 0 {
        return Err(rt.raise(Exc::ValueError, "bufsize cannot be negative"));
    }
    let output = output_with_size(rt, (bufsize as usize).max(1))?;
    let held = HeldBytes::new(rt, data)?;
    let input = held.as_slice();
    let result = release::released(rt, move || decompress_all(input, wbits, output));
    held.release(rt);
    finish(rt, result)
}

/// `zlib.decompress`: `inflate()` over all of `data`, `Z_FINISH` with the last chunk.
fn decompress_all(data: &[u8], wbits: c_int, mut output: Output) -> Result<Vec<u8>, Failure> {
    let mut stream = ZStream::boxed();
    stream.next_in = data.as_ptr();
    let err = inflate_init(&mut stream, wbits);
    match err {
        Z_OK => {}
        Z_MEM_ERROR => {
            return Err(Failure::Other(
                Exc::MemoryError,
                "Out of memory while decompressing data",
            ));
        }
        _ => {
            let message = zlib_message(&stream, err, "while preparing to decompress data");
            end_inflate(&mut stream);
            return Err(Failure::Zlib(message));
        }
    }
    let mut remains = data.len();
    let mut err;
    loop {
        arrange_input(&mut stream, &mut remains);
        let flush = if remains == 0 { Z_FINISH } else { Z_NO_FLUSH };
        loop {
            if output.full() {
                output.grow();
            }
            let available = give_window(&mut stream, &mut output);
            // SAFETY: as in `compress_all`.
            err = unsafe { inflate(&raw mut *stream, flush) };
            take_window(&stream, &mut output, available);
            match err {
                Z_OK | Z_BUF_ERROR | Z_STREAM_END => {}
                Z_MEM_ERROR => {
                    end_inflate(&mut stream);
                    return Err(Failure::Other(
                        Exc::MemoryError,
                        "Out of memory while decompressing data",
                    ));
                }
                _ => {
                    let message = zlib_message(&stream, err, "while decompressing data");
                    end_inflate(&mut stream);
                    return Err(Failure::Zlib(message));
                }
            }
            if stream.avail_out != 0 {
                break;
            }
        }
        if err == Z_STREAM_END || remains == 0 {
            break;
        }
    }
    if err != Z_STREAM_END {
        let message = zlib_message(&stream, err, "while decompressing data");
        end_inflate(&mut stream);
        return Err(Failure::Zlib(message));
    }
    let err = end_inflate(&mut stream);
    if err != Z_OK {
        return Err(Failure::Zlib(zlib_message(
            &stream,
            err,
            "while finishing decompression",
        )));
    }
    Ok(output.finish())
}

/// `Bun.deflateSync` and `Bun.gzipSync` over the same one-shot engine as `zlib.compress`.
pub(super) fn bun_compress(
    data: &[u8],
    gzip: bool,
    level: c_int,
    mem_level: c_int,
    strategy: c_int,
) -> Result<Vec<u8>, Option<String>> {
    #[cfg(x2_dlopen_z)]
    load_system_library().map_err(|message| Some(message.to_owned()))?;
    let window_bits = if gzip { 31 } else { -15 };
    let output = Output::with_size(data.len().clamp(64, DEF_BUF_SIZE)).ok_or(None)?;
    compress_all(data, level, window_bits, mem_level, strategy, output).map_err(bun_error)
}

/// `Bun.inflateSync` and `Bun.gunzipSync` stop at the first end-of-stream marker.
pub(super) fn bun_decompress(data: &[u8], window_bits: c_int) -> Result<Vec<u8>, Option<String>> {
    #[cfg(x2_dlopen_z)]
    load_system_library().map_err(|message| Some(message.to_owned()))?;
    let output = Output::with_size(data.len().clamp(32, DEF_BUF_SIZE)).ok_or(None)?;
    decompress_all(data, window_bits, output).map_err(bun_error)
}

/// Remove Python's operation context and synthetic messages when libz has no detail.
fn bun_error(failure: Failure) -> Option<String> {
    match failure {
        Failure::Other(Exc::MemoryError, _) => None,
        Failure::Zlib(message) if message == "Bad compression level"
            || message.starts_with("Error -2 while preparing ") =>
        {
            Some("Zlib error: Invalid argument".to_owned())
        }
        Failure::Zlib(message) => {
            let detail = message.split_once(": ").map(|(_, detail)| detail);
            Some(match detail {
                Some("incomplete or truncated stream" | "inconsistent stream state" | "invalid input data") | None =>
                    "Zlib returned an error".to_owned(),
                Some(detail) => detail.to_owned(),
            })
        }
        Failure::Other(_, message) => Some(message.to_owned()),
    }
}

// ---- Compress ----

struct CompressState {
    stream: Box<ZStream>,
    /// `deflateEnd` has not run yet.
    initialised: bool,
}

impl Drop for CompressState {
    fn drop(&mut self) {
        if self.initialised {
            end_deflate(&mut self.stream);
        }
    }
}

struct Compressor {
    /// Held by every method that uses the stream (CPython's per-object `mutex`), which runs
    /// libz with the GIL released.
    lock: NativeMutex,
    state: RefCell<CompressState>,
    /// The memory libz holds for the stream ([`deflate_bytes`]).
    native: usize,
}

// SAFETY: the payload owns only libz state; no GC references.
unsafe impl native::NativeObject for Compressor {
    fn external_bytes(&self) -> usize {
        self.native
    }
}

static COMPRESSOBJ: Signature = Signature {
    name: "compressobj",
    qualified: "zlib.compressobj",
    params: &["level", "method", "wbits", "memLevel", "strategy", "zdict"],
    positional_only: 0,
    positional: 6,
    required: 0,
};

fn compressobj(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [level, method, wbits, mem_level, strategy, zdict] =
        clinic::bind(rt, &COMPRESSOBJ, args, names)?;
    let level = clinic::c_int(rt, level, Z_DEFAULT_COMPRESSION)?;
    let method = clinic::c_int(rt, method, DEFLATED)?;
    let wbits = clinic::c_int(rt, wbits, MAX_WBITS)?;
    let mem_level = clinic::c_int(rt, mem_level, DEF_MEM_LEVEL)?;
    let strategy = clinic::c_int(rt, strategy, Z_DEFAULT_STRATEGY)?;
    let zdict = if zdict.is_missing() {
        None
    } else {
        Some(buffer::to_vec(rt, zdict)?)
    };
    let dictionary_length = match &zdict {
        None => 0,
        Some(dictionary) => c_uint::try_from(dictionary.len()).map_err(|_| {
            rt.raise(
                Exc::OverflowError,
                "zdict length does not fit in an unsigned int",
            )
        })?,
    };
    let mut stream = ZStream::boxed();
    let err = deflate_init(&mut stream, level, method, wbits, mem_level, strategy);
    match err {
        Z_OK => {}
        Z_MEM_ERROR => {
            return Err(rt.raise(
                Exc::MemoryError,
                "Can't allocate memory for compression object",
            ));
        }
        Z_STREAM_ERROR => return Err(rt.raise(Exc::ValueError, "Invalid initialization option")),
        _ => {
            let message = zlib_message(&stream, err, "while creating compression object");
            return Err(error(rt, message));
        }
    }
    let mut state = CompressState {
        stream,
        initialised: true,
    };
    if let Some(dictionary) = &zdict {
        // SAFETY: the dictionary is live for the call; libz reads it into its window.
        let err = unsafe {
            deflateSetDictionary(
                &raw mut *state.stream,
                dictionary.as_ptr(),
                dictionary_length,
            )
        };
        match err {
            Z_OK => {}
            Z_STREAM_ERROR => return Err(rt.raise(Exc::ValueError, "Invalid dictionary")),
            _ => return Err(rt.raise(Exc::ValueError, "deflateSetDictionary()")),
        }
    }
    let ty = registered(rt, &COMPRESS_TYPE);
    native::alloc(
        rt,
        ty,
        Compressor {
            lock: NativeMutex::new(),
            state: RefCell::new(state),
            native: deflate_bytes(wbits, mem_level),
        },
    )
}

fn compressor(value: &Value) -> &Compressor {
    native::get::<Compressor>(value).expect("method descriptor validates the receiver")
}

fn compress_method(rt: &mut Rt, this: Value, data: Value) -> PyResult<Value> {
    let held = HeldBytes::new(rt, data)?;
    let object = compressor(&this);
    let guard = object.lock.lock(rt);
    let result = {
        let mut state = object.state.borrow_mut();
        // SAFETY: the object's lock is held until the closure returns, so no other thread
        // uses the stream; it holds no heap object.
        let stream = unsafe { Detached::new(&mut *state.stream) };
        let input = held.as_slice();
        release::released(rt, move || compress_chunk(stream.into_inner(), input))
    };
    drop(guard);
    held.release(rt);
    finish(rt, result)
}

/// `Compress.compress`: `deflate()` with `Z_NO_FLUSH` until `data` is consumed.
fn compress_chunk(stream: &mut ZStream, data: &[u8]) -> Result<Vec<u8>, Failure> {
    let mut output = Output::new(None);
    stream.next_in = data.as_ptr();
    let mut remains = data.len();
    loop {
        arrange_input(stream, &mut remains);
        loop {
            if output.full() {
                output.grow();
            }
            let available = give_window(stream, &mut output);
            // SAFETY: as in `compress_all`; libz rejects a stream that was ended.
            let err = unsafe { deflate(&raw mut *stream, Z_NO_FLUSH) };
            take_window(stream, &mut output, available);
            if err == Z_STREAM_ERROR {
                return Err(Failure::Zlib(zlib_message(
                    stream,
                    err,
                    "while compressing data",
                )));
            }
            if stream.avail_out != 0 {
                break;
            }
        }
        if remains == 0 {
            break;
        }
    }
    Ok(output.finish())
}

fn flush_method(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let mode = match args {
        [] => Z_FINISH,
        [mode] => clinic::c_int(rt, *mode, Z_FINISH)?,
        _ => unreachable!("arity checked by the descriptor"),
    };
    if mode == Z_NO_FLUSH {
        return bytes::from_bytes(rt, &[]);
    }
    let object = compressor(&this);
    let _guard = object.lock.lock(rt);
    let result = {
        let mut borrowed = object.state.borrow_mut();
        // SAFETY: as in `compress_method`.
        let state = unsafe { Detached::new(&mut *borrowed) };
        release::released(rt, move || flush_compress(state.into_inner(), mode))
    };
    finish(rt, result)
}

/// `Compress.flush`: `deflate()` with `mode` until the output is complete; `Z_FINISH`
/// also ends the stream.
fn flush_compress(state: &mut CompressState, mode: c_int) -> Result<Vec<u8>, Failure> {
    let stream = &mut *state.stream;
    stream.avail_in = 0;
    let mut output = Output::new(None);
    let mut err;
    loop {
        if output.full() {
            output.grow();
        }
        let available = give_window(stream, &mut output);
        // SAFETY: no input; `next_out`/`avail_out` describe the unwritten window.
        err = unsafe { deflate(&raw mut *stream, mode) };
        take_window(stream, &mut output, available);
        if err == Z_STREAM_ERROR {
            return Err(Failure::Zlib(zlib_message(stream, err, "while flushing")));
        }
        if stream.avail_out != 0 {
            break;
        }
    }
    if err == Z_STREAM_END && mode == Z_FINISH {
        let err = end_deflate(stream);
        if err != Z_OK {
            return Err(Failure::Zlib(zlib_message(
                stream,
                err,
                "while finishing compression",
            )));
        }
        state.initialised = false;
    } else if err != Z_OK && err != Z_BUF_ERROR {
        return Err(Failure::Zlib(zlib_message(stream, err, "while flushing")));
    }
    Ok(output.finish())
}

fn compress_copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = compressor(&this);
    let copied = {
        let _guard = object.lock.lock(rt);
        let mut state = object.state.borrow_mut();
        let mut stream = ZStream::boxed();
        // SAFETY: libz duplicates the source's state into the fresh boxed destination and
        // rejects a source without state.
        let err = unsafe { deflateCopy(&raw mut *stream, &raw mut *state.stream) };
        match err {
            Z_OK => Ok(CompressState {
                stream,
                initialised: true,
            }),
            Z_STREAM_ERROR => Err(Failure::Other(Exc::ValueError, "Inconsistent stream state")),
            Z_MEM_ERROR => Err(Failure::Other(
                Exc::MemoryError,
                "Can't allocate memory for compression object",
            )),
            _ => Err(Failure::Zlib(zlib_message(
                &state.stream,
                err,
                "while copying compression object",
            ))),
        }
    };
    let state = copied.map_err(|failure| raise_failure(rt, failure))?;
    let native = object.native;
    let ty = registered(rt, &COMPRESS_TYPE);
    native::alloc(
        rt,
        ty,
        Compressor {
            lock: NativeMutex::new(),
            state: RefCell::new(state),
            native,
        },
    )
}

fn compress_deepcopy(rt: &mut Rt, this: Value, _memo: Value) -> PyResult<Value> {
    compress_copy(rt, this)
}

fn no_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let name = Gc::<Type>::downcast(class).map_or_else(String::new, |ty| {
        let qualified = if ty == registered(rt, &COMPRESS_TYPE) {
            "zlib.Compress"
        } else {
            "zlib.Decompress"
        };
        qualified.to_owned()
    });
    Err(rt.raise(Exc::TypeError, format!("cannot create '{name}' instances")))
}

static COMPRESS_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(no_new)),
    MethodDef::method("compress", NativeFn::OneArg(compress_method)).with_doc(
        "compress($self, data, /)\n--\n\nReturns a bytes object containing compressed data.",
    ),
    MethodDef::method("flush", NativeFn::Positional { min: 0, max: 1, f: flush_method })
        .with_doc("flush($self, mode=zlib.Z_FINISH, /)\n--\n\nReturn a bytes object containing any remaining compressed data."),
    MethodDef::method("copy", NativeFn::NoArgs(compress_copy))
        .with_doc("copy($self, /)\n--\n\nReturn a copy of the compression object."),
    MethodDef::method("__copy__", NativeFn::NoArgs(compress_copy)),
    MethodDef::method("__deepcopy__", NativeFn::OneArg(compress_deepcopy)),
];

// ---- Decompress ----

struct DecompressState {
    stream: Box<ZStream>,
    /// `inflateEnd` has not run yet (`flush()` ends the stream at its end).
    initialised: bool,
    eof: bool,
    unused_data: Vec<u8>,
    unconsumed_tail: Vec<u8>,
}

impl Drop for DecompressState {
    fn drop(&mut self) {
        if self.initialised {
            end_inflate(&mut self.stream);
        }
    }
}

impl DecompressState {
    /// Whether `inflate()` may still ask for the preset dictionary: it does so at the start
    /// of a stream, before any output.
    fn may_need_dictionary(&self) -> bool {
        self.initialised && !self.eof && self.stream.total_out == 0
    }
}

struct Decompressor {
    /// Held by every method that uses the state (CPython's per-object `mutex`), which runs
    /// libz with the GIL released.
    lock: NativeMutex,
    state: RefCell<DecompressState>,
    /// The `zdict` argument, read whenever libz asks for the dictionary.
    zdict: Option<Value>,
    /// The memory libz holds for the stream ([`inflate_bytes`]).
    native: usize,
}

// SAFETY: the one GC edge (`zdict`) is reported; destruction only ends the libz stream.
unsafe impl native::NativeObject for Decompressor {
    fn trace(&self, tracer: &mut Tracer) {
        if let Some(zdict) = self.zdict {
            tracer.value(zdict);
        }
    }

    fn external_bytes(&self) -> usize {
        self.native
    }
}

static DECOMPRESSOBJ: Signature = Signature {
    name: "decompressobj",
    qualified: "zlib.decompressobj",
    params: &["wbits", "zdict"],
    positional_only: 0,
    positional: 2,
    required: 0,
};

/// The new stream of a decompressor (`Decompress` or `_ZlibDecompressor`).
fn new_inflate_stream(rt: &mut Rt, wbits: c_int) -> PyResult<Box<ZStream>> {
    let mut stream = ZStream::boxed();
    let err = inflate_init(&mut stream, wbits);
    match err {
        Z_OK => Ok(stream),
        Z_STREAM_ERROR => Err(rt.raise(Exc::ValueError, "Invalid initialization option")),
        Z_MEM_ERROR => Err(rt.raise(
            Exc::MemoryError,
            "Can't allocate memory for decompression object",
        )),
        _ => {
            let message = zlib_message(&stream, err, "while creating decompression object");
            Err(error(rt, message))
        }
    }
}

/// Loads the dictionary of `zdict` into a raw stream at creation.
fn set_initial_dictionary(rt: &mut Rt, stream: &mut ZStream, zdict: Value) -> PyResult<()> {
    let dictionary = buffer::to_vec(rt, zdict)?;
    set_dictionary(stream, &dictionary).map_err(|failure| raise_failure(rt, failure))
}

fn decompressobj(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [wbits, zdict] = clinic::bind(rt, &DECOMPRESSOBJ, args, names)?;
    let wbits = clinic::c_int(rt, wbits, MAX_WBITS)?;
    let zdict = if zdict.is_missing() {
        None
    } else if buffer::supports(rt, zdict)? {
        Some(zdict)
    } else {
        return Err(rt.raise(
            Exc::TypeError,
            "zdict argument must support the buffer protocol",
        ));
    };
    let stream = new_inflate_stream(rt, wbits)?;
    let mut state = DecompressState {
        stream,
        initialised: true,
        eof: false,
        unused_data: Vec::new(),
        unconsumed_tail: Vec::new(),
    };
    if let Some(zdict) = zdict
        && wbits < 0
    {
        set_initial_dictionary(rt, &mut state.stream, zdict)?;
    }
    let native = inflate_bytes(wbits);
    let ty = registered(rt, &DECOMPRESS_TYPE);
    native::alloc(
        rt,
        ty,
        Decompressor {
            lock: NativeMutex::new(),
            state: RefCell::new(state),
            zdict,
            native,
        },
    )
}

fn decompressor(value: &Value) -> &Decompressor {
    native::get::<Decompressor>(value).expect("method descriptor validates the receiver")
}

/// The dictionary bytes a `Decompress` call may hand to libz, read before the call by the
/// holder of the object's lock, which it drops while the `zdict` exporter (possibly Python
/// code) runs.
fn pending_dictionary(rt: &mut Rt, object: &Decompressor) -> PyResult<Option<Vec<u8>>> {
    match object.zdict {
        Some(zdict) if object.state.borrow().may_need_dictionary() => object
            .lock
            .unlocked(rt, |rt| buffer::to_vec(rt, zdict))
            .map(Some),
        _ => Ok(None),
    }
}

/// CPython's `save_unconsumed_input`: after a call that fed `data`, keeps the input past
/// the end of the stream in `unused_data` and input left over by an output limit in
/// `unconsumed_tail`.
fn save_unconsumed_input(state: &mut DecompressState, data: &[u8], err: c_int) {
    let consumed = |next_in: *const u8| {
        next_in
            .addr()
            .saturating_sub(data.as_ptr().addr())
            .min(data.len())
    };
    if err == Z_STREAM_END && state.stream.avail_in > 0 {
        let start = consumed(state.stream.next_in);
        state.unused_data.extend_from_slice(&data[start..]);
        state.stream.next_in = data.as_ptr_range().end;
        state.stream.avail_in = 0;
    }
    if state.stream.avail_in > 0 || !state.unconsumed_tail.is_empty() {
        let start = consumed(state.stream.next_in);
        state.unconsumed_tail = data[start..].to_vec();
    }
}

static DECOMPRESS_METHOD: Signature = Signature {
    name: "decompress",
    qualified: "decompress",
    params: &["data", "max_length"],
    positional_only: 1,
    positional: 2,
    required: 1,
};

fn decompress_method(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, max_length] = clinic::bind(rt, &DECOMPRESS_METHOD, args, names)?;
    require_buffer(rt, data)?;
    let max_length = clinic::ssize(rt, max_length, 0)?;
    if max_length < 0 {
        return Err(rt.raise(Exc::ValueError, "max_length cannot be negative"));
    }
    let limit = (max_length > 0).then_some(max_length as usize);
    let held = HeldBytes::new(rt, data)?;
    let object = decompressor(&this);
    let guard = object.lock.lock(rt);
    let dictionary = match pending_dictionary(rt, object) {
        Ok(dictionary) => dictionary,
        Err(raised) => {
            drop(guard);
            held.release(rt);
            return Err(raised);
        }
    };
    let result = {
        let mut borrowed = object.state.borrow_mut();
        // SAFETY: the object's lock is held until the closure returns, so no other thread
        // uses the state; it holds no heap object.
        let state = unsafe { Detached::new(&mut *borrowed) };
        let input = held.as_slice();
        let dictionary = dictionary.as_deref();
        release::released(rt, move || {
            decompress_chunk(state.into_inner(), input, limit, dictionary)
        })
    };
    drop(guard);
    held.release(rt);
    finish(rt, result)
}

/// `Decompress.decompress`: `inflate()` with `Z_SYNC_FLUSH` until `data` is consumed, the
/// stream ends or the output reaches `limit`.
fn decompress_chunk(
    state: &mut DecompressState,
    data: &[u8],
    limit: Option<usize>,
    dictionary: Option<&[u8]>,
) -> Result<Vec<u8>, Failure> {
    let mut output = Output::new(limit);
    let stream = &mut *state.stream;
    stream.next_in = data.as_ptr();
    let mut remains = data.len();
    let mut err = Z_OK;
    'run: loop {
        arrange_input(stream, &mut remains);
        loop {
            if output.full() {
                if output.at_limit() {
                    break 'run;
                }
                output.grow();
            }
            let available = give_window(stream, &mut output);
            // SAFETY: as in `compress_all`; libz rejects a stream that was ended.
            err = unsafe { inflate(&raw mut *stream, Z_SYNC_FLUSH) };
            take_window(stream, &mut output, available);
            match (err, dictionary) {
                (Z_OK | Z_BUF_ERROR | Z_STREAM_END, _) => {}
                (Z_NEED_DICT, Some(dictionary)) => set_dictionary(stream, dictionary)?,
                _ => break 'run,
            }
            if stream.avail_out != 0 && err != Z_NEED_DICT {
                break;
            }
        }
        if err == Z_STREAM_END || remains == 0 {
            break;
        }
    }
    save_unconsumed_input(state, data, err);
    if err == Z_STREAM_END {
        state.eof = true;
    } else if err != Z_OK && err != Z_BUF_ERROR {
        return Err(Failure::Zlib(zlib_message(
            &state.stream,
            err,
            "while decompressing data",
        )));
    }
    Ok(output.finish())
}

fn decompress_flush(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let length = match args {
        [] => DEF_BUF_SIZE as isize,
        [length] => clinic::ssize(rt, *length, DEF_BUF_SIZE as isize)?,
        _ => unreachable!("arity checked by the descriptor"),
    };
    if length <= 0 {
        return Err(rt.raise(Exc::ValueError, "length must be greater than zero"));
    }
    let object = decompressor(&this);
    let _guard = object.lock.lock(rt);
    if !object.state.borrow().initialised {
        return bytes::from_bytes(rt, &[]);
    }
    let output = output_with_size(rt, length as usize)?;
    let result = {
        let mut borrowed = object.state.borrow_mut();
        let tail = mem::take(&mut borrowed.unconsumed_tail);
        // SAFETY: as in `decompress_method`.
        let state = unsafe { Detached::new(&mut *borrowed) };
        release::released(rt, move || {
            flush_decompress(state.into_inner(), &tail, output)
        })
    };
    finish(rt, result)
}

/// `Decompress.flush`: `inflate()` over the unconsumed tail, `Z_FINISH` with its last
/// chunk; the end of the stream ends libz's state.
fn flush_decompress(
    state: &mut DecompressState,
    tail: &[u8],
    mut output: Output,
) -> Result<Vec<u8>, Failure> {
    let stream = &mut *state.stream;
    stream.next_in = tail.as_ptr();
    let mut remains = tail.len();
    let mut err;
    'run: loop {
        arrange_input(stream, &mut remains);
        let flush = if remains == 0 { Z_FINISH } else { Z_NO_FLUSH };
        loop {
            if output.full() {
                output.grow();
            }
            let available = give_window(stream, &mut output);
            // SAFETY: as in `compress_all`.
            err = unsafe { inflate(&raw mut *stream, flush) };
            take_window(stream, &mut output, available);
            if !matches!(err, Z_OK | Z_BUF_ERROR | Z_STREAM_END) {
                break 'run;
            }
            if stream.avail_out != 0 {
                break;
            }
        }
        if err == Z_STREAM_END || remains == 0 {
            break;
        }
    }
    save_unconsumed_input(state, tail, err);
    if err == Z_STREAM_END {
        state.eof = true;
        state.initialised = false;
        let err = end_inflate(&mut state.stream);
        if err != Z_OK {
            return Err(Failure::Zlib(zlib_message(
                &state.stream,
                err,
                "while finishing decompression",
            )));
        }
    } else if err != Z_OK && err != Z_BUF_ERROR {
        return Err(Failure::Zlib(zlib_message(
            &state.stream,
            err,
            "while decompressing data",
        )));
    }
    Ok(output.finish())
}

fn decompress_copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = decompressor(&this);
    let copied = {
        let _guard = object.lock.lock(rt);
        let mut state = object.state.borrow_mut();
        let mut stream = ZStream::boxed();
        // SAFETY: as in `compress_copy`.
        let err = unsafe { inflateCopy(&raw mut *stream, &raw mut *state.stream) };
        match err {
            Z_OK => Ok(DecompressState {
                stream,
                initialised: true,
                eof: state.eof,
                unused_data: state.unused_data.clone(),
                unconsumed_tail: state.unconsumed_tail.clone(),
            }),
            Z_STREAM_ERROR => Err(Failure::Other(Exc::ValueError, "Inconsistent stream state")),
            Z_MEM_ERROR => Err(Failure::Other(
                Exc::MemoryError,
                "Can't allocate memory for decompression object",
            )),
            _ => Err(Failure::Zlib(zlib_message(
                &state.stream,
                err,
                "while copying decompression object",
            ))),
        }
    };
    let state = copied.map_err(|failure| raise_failure(rt, failure))?;
    let zdict = object.zdict;
    let native = object.native;
    let ty = registered(rt, &DECOMPRESS_TYPE);
    native::alloc(
        rt,
        ty,
        Decompressor {
            lock: NativeMutex::new(),
            state: RefCell::new(state),
            zdict,
            native,
        },
    )
}

fn decompress_deepcopy(rt: &mut Rt, this: Value, _memo: Value) -> PyResult<Value> {
    decompress_copy(rt, this)
}

fn unused_data(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = decompressor(&this);
    let data = {
        let _guard = object.lock.lock(rt);
        object.state.borrow().unused_data.clone()
    };
    bytes::from_bytes(rt, &data)
}

fn unconsumed_tail(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = decompressor(&this);
    let data = {
        let _guard = object.lock.lock(rt);
        object.state.borrow().unconsumed_tail.clone()
    };
    bytes::from_bytes(rt, &data)
}

fn eof(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = decompressor(&this);
    let _guard = object.lock.lock(rt);
    Ok(Value::from_bool(object.state.borrow().eof))
}

static DECOMPRESS_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(no_new)),
    MethodDef::method("decompress", NativeFn::Keywords(decompress_method)).with_doc(
        "decompress($self, data, /, max_length=0)\n--\n\nReturn a bytes object containing the decompressed version of the data.",
    ),
    MethodDef::method("flush", NativeFn::Positional { min: 0, max: 1, f: decompress_flush })
        .with_doc("flush($self, length=zlib.DEF_BUF_SIZE, /)\n--\n\nReturn a bytes object containing any remaining decompressed data."),
    MethodDef::method("copy", NativeFn::NoArgs(decompress_copy))
        .with_doc("copy($self, /)\n--\n\nReturn a copy of the decompression object."),
    MethodDef::method("__copy__", NativeFn::NoArgs(decompress_copy)),
    MethodDef::method("__deepcopy__", NativeFn::OneArg(decompress_deepcopy)),
    MethodDef::getter("unused_data", unused_data),
    MethodDef::getter("unconsumed_tail", unconsumed_tail),
    MethodDef::getter("eof", eof).as_member(),
];

// ---- _ZlibDecompressor ----

/// What CPython reports when libz asks a `_ZlibDecompressor` for a dictionary: its
/// `decompress_buf` fails without setting an exception.
const NEED_DICT_MESSAGE: &str = "<method 'decompress' of 'zlib._ZlibDecompressor' objects> returned NULL without setting an exception";

struct ZlibState {
    stream: Box<ZStream>,
    /// `inflateEnd` has not run yet (it runs at the end of the stream).
    initialised: bool,
    eof: bool,
    needs_input: bool,
    /// Input that was not consumed yet (CPython's `input_buffer`).
    pending: Vec<u8>,
    unused_data: Vec<u8>,
}

impl Drop for ZlibState {
    fn drop(&mut self) {
        if self.initialised {
            end_inflate(&mut self.stream);
        }
    }
}

struct ZlibDecompressor {
    /// Held by every method that uses the state (CPython's per-object `mutex`), which runs
    /// libz with the GIL released.
    lock: NativeMutex,
    state: RefCell<ZlibState>,
    /// The memory libz holds for the stream ([`inflate_bytes`]).
    native: usize,
}

// SAFETY: the payload owns only libz state and Rust buffers; no GC references.
unsafe impl native::NativeObject for ZlibDecompressor {
    fn external_bytes(&self) -> usize {
        let state = self.state.borrow();
        self.native + state.pending.capacity() + state.unused_data.capacity()
    }
}

static ZLIB_DECOMPRESSOR_NEW: Signature = Signature {
    name: "_ZlibDecompressor",
    qualified: "zlib._ZlibDecompressor",
    params: &["wbits", "zdict"],
    positional_only: 0,
    positional: 2,
    required: 0,
};

fn zlib_decompressor_new(
    rt: &mut Rt,
    class: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [wbits, zdict] = clinic::bind(rt, &ZLIB_DECOMPRESSOR_NEW, args, names)?;
    let wbits = clinic::c_int(rt, wbits, MAX_WBITS)?;
    let stream = new_inflate_stream(rt, wbits)?;
    let mut state = ZlibState {
        stream,
        initialised: true,
        eof: false,
        needs_input: true,
        pending: Vec::new(),
        unused_data: Vec::new(),
    };
    if !zdict.is_missing() && wbits < 0 {
        set_initial_dictionary(rt, &mut state.stream, zdict)?;
    }
    let ty = Gc::<Type>::downcast(class).expect("constructor receives its class");
    native::alloc(
        rt,
        ty,
        ZlibDecompressor {
            lock: NativeMutex::new(),
            state: RefCell::new(state),
            native: inflate_bytes(wbits),
        },
    )
}

fn zlib_decompressor(value: &Value) -> &ZlibDecompressor {
    native::get::<ZlibDecompressor>(value).expect("method descriptor validates the receiver")
}

static ZLIB_DECOMPRESS_METHOD: Signature = Signature {
    name: "decompress",
    qualified: "decompress",
    params: &["data", "max_length"],
    positional_only: 0,
    positional: 2,
    required: 1,
};

/// Why a `_ZlibDecompressor.decompress` call produced no output.
enum Refusal {
    Eof,
    Failed(Failure),
}

fn zlib_decompress(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, max_length] = clinic::bind(rt, &ZLIB_DECOMPRESS_METHOD, args, names)?;
    require_buffer(rt, data)?;
    let max_length = clinic::ssize(rt, max_length, -1)?;
    let held = HeldBytes::new(rt, data)?;
    let object = zlib_decompressor(&this);
    let guard = object.lock.lock(rt);
    let result = {
        let mut borrowed = object.state.borrow_mut();
        if borrowed.eof {
            Err(Refusal::Eof)
        } else {
            // SAFETY: the object's lock is held until the closure returns, so no other
            // thread uses the state; it holds no heap object.
            let state = unsafe { Detached::new(&mut *borrowed) };
            let input = held.as_slice();
            release::released(rt, move || {
                zlib_decompress_input(state.into_inner(), input, max_length)
            })
            .map_err(Refusal::Failed)
        }
    };
    native::sync_external::<ZlibDecompressor>(rt, &this);
    drop(guard);
    held.release(rt);
    match result {
        Ok(output) => bytes::from_bytes(rt, &output),
        Err(Refusal::Eof) => Err(rt.raise(Exc::EOFError, "End of stream already reached")),
        Err(Refusal::Failed(failure)) => Err(raise_failure(rt, failure)),
    }
}

/// CPython's `decompress`: prepends the pending input, decompresses, and keeps what is
/// left as pending input or `unused_data`; a failure drops the pending input.
fn zlib_decompress_input(
    state: &mut ZlibState,
    data: &[u8],
    max_length: isize,
) -> Result<Vec<u8>, Failure> {
    let mut buffered = mem::take(&mut state.pending);
    let input: &[u8] = if buffered.is_empty() {
        data
    } else {
        buffered.extend_from_slice(data);
        &buffered
    };
    let (output, consumed) = zlib_decompress_buf(state, input, max_length)?;
    let rest = &input[consumed.min(input.len())..];
    if state.eof {
        state.needs_input = false;
        if !rest.is_empty() {
            state.unused_data = rest.to_vec();
        }
    } else if rest.is_empty() {
        state.needs_input = true;
    } else {
        state.needs_input = false;
        state.pending = rest.to_vec();
    }
    Ok(output)
}

/// CPython's `decompress_buf` for `_ZlibDecompressor`: one output buffer that doubles up to
/// `max_length`; returns the output and how much input was consumed.
fn zlib_decompress_buf(
    state: &mut ZlibState,
    input: &[u8],
    max_length: isize,
) -> Result<(Vec<u8>, usize), Failure> {
    const NO_MEMORY: Failure = Failure::Other(
        Exc::MemoryError,
        "Insufficient memory for buffer allocation",
    );
    let (hard_limit, mut length) = if max_length < 0 || max_length == isize::MAX {
        (isize::MAX as usize, DEF_BUF_SIZE)
    } else {
        let limit = max_length as usize;
        (limit, limit.min(DEF_MAX_INITIAL_BUF_SIZE))
    };
    let stream = &mut *state.stream;
    stream.next_in = input.as_ptr();
    let mut remains = input.len();
    let mut output: Vec<u8> = Vec::new();
    output.try_reserve_exact(length).map_err(|_| NO_MEMORY)?;
    let mut err = Z_OK;
    // The first window is the buffer allocated above, even when it is empty.
    let mut allocated = false;
    loop {
        arrange_input(stream, &mut remains);
        loop {
            if allocated && output.len() == length {
                if length == hard_limit {
                    break;
                }
                let grown = if length <= hard_limit >> 1 {
                    length << 1
                } else {
                    hard_limit
                };
                output
                    .try_reserve_exact(grown - output.len())
                    .map_err(|_| NO_MEMORY)?;
                length = grown;
            }
            allocated = true;
            let available = (length - output.len()).min(c_uint::MAX as usize);
            stream.next_out = output.spare_capacity_mut().as_mut_ptr().cast();
            stream.avail_out = available as c_uint;
            // SAFETY: `next_in`/`avail_in` describe live input and `next_out`/`avail_out`
            // reserved, unwritten capacity of `output`.
            err = unsafe { inflate(&raw mut *stream, Z_SYNC_FLUSH) };
            let written = available - stream.avail_out as usize;
            // SAFETY: libz initialized `written` bytes after the current length, within the
            // reserved capacity.
            unsafe { output.set_len(output.len() + written) };
            if err == Z_NEED_DICT {
                return Err(Failure::Other(Exc::SystemError, NEED_DICT_MESSAGE));
            }
            if stream.avail_out != 0 {
                break;
            }
        }
        if err == Z_STREAM_END || remains == 0 {
            break;
        }
    }
    if err == Z_STREAM_END {
        state.eof = true;
        state.initialised = false;
        let err = end_inflate(&mut state.stream);
        if err != Z_OK {
            return Err(Failure::Zlib(zlib_message(
                &state.stream,
                err,
                "while finishing decompression",
            )));
        }
    } else if err != Z_OK && err != Z_BUF_ERROR {
        return Err(Failure::Zlib(zlib_message(
            &state.stream,
            err,
            "while decompressing data",
        )));
    }
    let consumed = input.len() - remains - state.stream.avail_in as usize;
    Ok((output, consumed))
}

fn zlib_eof(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = zlib_decompressor(&this);
    let _guard = object.lock.lock(rt);
    Ok(Value::from_bool(object.state.borrow().eof))
}

fn zlib_needs_input(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = zlib_decompressor(&this);
    let _guard = object.lock.lock(rt);
    Ok(Value::from_bool(object.state.borrow().needs_input))
}

fn zlib_unused_data(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = zlib_decompressor(&this);
    let data = {
        let _guard = object.lock.lock(rt);
        object.state.borrow().unused_data.clone()
    };
    bytes::from_bytes(rt, &data)
}

static ZLIB_DECOMPRESSOR_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(zlib_decompressor_new)),
    MethodDef::method("decompress", NativeFn::Keywords(zlib_decompress)).with_doc(
        "decompress($self, /, data, max_length=-1)\n--\n\nDecompress *data*, returning uncompressed data as bytes.",
    ),
    MethodDef::getter("eof", zlib_eof).as_member(),
    MethodDef::getter("needs_input", zlib_needs_input).as_member(),
    MethodDef::getter("unused_data", zlib_unused_data),
];

/// The arguments for which `crc32`/`adler32` are leaves: exact `bytes` no longer than
/// [`CHECKSUM_RELEASE_SIZE`] (exported without Python, summed with the GIL held), and a
/// start value whose `__index__` is itself and that `clinic::u32_mask` takes without its
/// out-of-range `DeprecationWarning`.
const CHECKSUM_LEAF: &[LeafArg] = &[
    LeafArg::Bytes { max_len: CHECKSUM_RELEASE_SIZE as u32 },
    LeafArg::Int { min: i32::MIN as i64, max: u32::MAX as i64 },
];

static METHODS: &[MethodDef] = &[
    // The buffer export may allocate, and so raise `MemoryError`.
    MethodDef::method("adler32", NativeFn::Keywords(adler32_function))
        .as_leaf_when(SigEffects::ALLOCATES.union(SigEffects::THROWS), CHECKSUM_LEAF),
    MethodDef::method(
        "adler32_combine",
        NativeFn::Keywords(adler32_combine_function),
    ),
    MethodDef::method("crc32", NativeFn::Keywords(crc32_function))
        .as_leaf_when(SigEffects::ALLOCATES.union(SigEffects::THROWS), CHECKSUM_LEAF),
    MethodDef::method("crc32_combine", NativeFn::Keywords(crc32_combine_function)),
    MethodDef::method("__getattr__", NativeFn::Keywords(module_getattr)),
    MethodDef::method("compress", NativeFn::Keywords(compress)),
    MethodDef::method("decompress", NativeFn::Keywords(decompress)),
    MethodDef::method("compressobj", NativeFn::Keywords(compressobj)),
    MethodDef::method("decompressobj", NativeFn::Keywords(decompressobj)),
];

/// `_ZlibDecompressor.__doc__` (with its text signature), as CPython 3.15 spells it.
const ZLIB_DECOMPRESSOR_DOC: &str = "_ZlibDecompressor(wbits=MAX_WBITS, zdict=b\'\')\n--\n\nCreate a decompressor object for decompressing data incrementally.\n\n  zdict\n    The predefined compression dictionary. This is a sequence of bytes\n    (such as a bytes object) containing subsequences that are expected\n    to occur frequently in the data that is to be compressed. Those\n    subsequences that are expected to be most common should come at the\n    end of the dictionary. This must be the same dictionary as used by the\n    compressor that produced the input data.";

fn new_type(
    vm: &mut VmThread,
    key: &'static TypeKey,
    name: &'static str,
    doc: Option<&'static str>,
    methods: &'static [MethodDef],
) -> PyResult<()> {
    if vm.registered_type(key).is_none() {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name,
                module: "zlib",
                doc,
                layout: native::layout(0),
                flags: TypeFlags::NONE,
                methods,
            },
            &[],
        )?;
        vm.register_type(key, ty);
    }
    Ok(())
}

/// Creates `zlib`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    // A missing library fails the import, as a missing dependency of CPython's extension does.
    #[cfg(x2_dlopen_z)]
    load_system_library()
        .map_err(|message| vm.rt.raise(objects::Exc::ImportError, message.to_owned()))?;
    if vm.registered_type(&ERROR_TYPE).is_none() {
        let base = vm.rt.ty(BuiltinType::Exception).value(&vm.rt);
        let class = super::binascii::new_exception(vm, "zlib", "error", base)?;
        vm.register_type(&ERROR_TYPE, class);
    }
    new_type(vm, &COMPRESS_TYPE, "Compress", None, COMPRESS_METHODS)?;
    new_type(vm, &DECOMPRESS_TYPE, "Decompress", None, DECOMPRESS_METHODS)?;
    new_type(
        vm,
        &ZLIB_DECOMPRESSOR_TYPE,
        "_ZlibDecompressor",
        Some(ZLIB_DECOMPRESSOR_DOC),
        ZLIB_DECOMPRESSOR_METHODS,
    )?;
    let name = intern::intern_static(&mut vm.rt, "zlib")?;
    let module = vm::module::new(&mut vm.rt, name)?.value(&vm.rt);
    let doc = string::from_str(
        &mut vm.rt,
        "The functions in this module allow compression and decompression using the\nzlib library, which is based on GNU zip.\n\nadler32(string[, start]) -- Compute an Adler-32 checksum.\nadler32_combine(adler1, adler2, len2, /) -- Combine two Adler-32 checksums.\ncompress(data[, level]) -- Compress data, with compression level 0-9 or -1.\ncompressobj([level[, ...]]) -- Return a compressor object.\ncrc32(string[, start]) -- Compute a CRC-32 checksum.\ncrc32_combine(crc1, crc2, len2, /) -- Combine two CRC-32 checksums.\ndecompress(string,[wbits],[bufsize]) -- Decompresses a compressed string.\ndecompressobj([wbits[, zdict]]) -- Return a decompressor object.\n\n'wbits' is window buffer size and container format.\nCompressor objects support compress() and flush() methods; decompressor\nobjects support decompress() and flush().",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for definition in METHODS {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    let error_class = vm
        .registered_type(&ERROR_TYPE)
        .expect("registered")
        .value(&vm.rt);
    crate::module::add(vm, module, "error", error_class)?;
    let decompressor = vm
        .registered_type(&ZLIB_DECOMPRESSOR_TYPE)
        .expect("registered")
        .value(&vm.rt);
    crate::module::add(vm, module, "_ZlibDecompressor", decompressor)?;
    for (name, value) in [
        ("MAX_WBITS", MAX_WBITS),
        ("DEFLATED", DEFLATED),
        ("DEF_MEM_LEVEL", DEF_MEM_LEVEL),
        ("DEF_BUF_SIZE", DEF_BUF_SIZE as c_int),
        ("Z_NO_COMPRESSION", 0),
        ("Z_BEST_SPEED", 1),
        ("Z_BEST_COMPRESSION", 9),
        ("Z_DEFAULT_COMPRESSION", Z_DEFAULT_COMPRESSION),
        ("Z_FILTERED", Z_FILTERED),
        ("Z_HUFFMAN_ONLY", Z_HUFFMAN_ONLY),
        ("Z_RLE", Z_RLE),
        ("Z_FIXED", Z_FIXED),
        ("Z_DEFAULT_STRATEGY", Z_DEFAULT_STRATEGY),
        ("Z_NO_FLUSH", Z_NO_FLUSH),
        ("Z_PARTIAL_FLUSH", Z_PARTIAL_FLUSH),
        ("Z_SYNC_FLUSH", Z_SYNC_FLUSH),
        ("Z_FULL_FLUSH", Z_FULL_FLUSH),
        ("Z_FINISH", Z_FINISH),
        ("Z_BLOCK", Z_BLOCK),
        ("Z_TREES", Z_TREES),
    ] {
        let value = Value::int(i64::from(value)).expect("small constant");
        crate::module::add(vm, module, name, value)?;
    }
    let version = library_version();
    for name in ["ZLIB_VERSION", "ZLIB_RUNTIME_VERSION"] {
        let value = string::from_str(&mut vm.rt, &version)?;
        crate::module::add(vm, module, name, value)?;
    }
    Ok(module)
}
