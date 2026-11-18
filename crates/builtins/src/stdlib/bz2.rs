//! `_bz2`: `BZ2Compressor` and `BZ2Decompressor` over the system libbzip2 (ADR 0049).
//!
//! A port of CPython 3.15's `Modules/_bz2module.c`: the same libbzip2 calls, so compressed
//! bytes, error mapping, `max_length` handling, `needs_input`, `eof` and `unused_data` match.

use core::cell::RefCell;
use core::ffi::{c_char, c_int, c_uint, c_void};
use core::ptr;

use abi::Value;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Type, TypeFlags, bytes, native,
    tuple,
};
use vm::{TypeKey, VmThread};

use super::clinic::{self, Signature};
use super::release::{self, Detached, HeldBytes, NativeMutex};

/// Registry identity of `_bz2.BZ2Compressor`.
pub static COMPRESSOR_TYPE: TypeKey = TypeKey::new("_bz2.BZ2Compressor");
/// Registry identity of `_bz2.BZ2Decompressor`.
pub static DECOMPRESSOR_TYPE: TypeKey = TypeKey::new("_bz2.BZ2Decompressor");

// ---- libbzip2 ----

/// `bz_stream` of `bzlib.h` (libbzip2 1.0.x).
#[repr(C)]
struct BzStream {
    next_in: *mut c_char,
    avail_in: c_uint,
    total_in_lo32: c_uint,
    total_in_hi32: c_uint,
    next_out: *mut c_char,
    avail_out: c_uint,
    total_out_lo32: c_uint,
    total_out_hi32: c_uint,
    state: *mut c_void,
    bzalloc: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int) -> *mut c_void>,
    bzfree: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    opaque: *mut c_void,
}

impl BzStream {
    /// A stream with libbzip2's default allocator, to be boxed so its address stays
    /// fixed (the library's state points back at it).
    const fn new() -> Self {
        Self {
            next_in: ptr::null_mut(),
            avail_in: 0,
            total_in_lo32: 0,
            total_in_hi32: 0,
            next_out: ptr::null_mut(),
            avail_out: 0,
            total_out_lo32: 0,
            total_out_hi32: 0,
            state: ptr::null_mut(),
            bzalloc: None,
            bzfree: None,
            opaque: ptr::null_mut(),
        }
    }
}

const BZ_RUN: c_int = 0;
const BZ_FINISH: c_int = 2;
const BZ_OK: c_int = 0;
const BZ_RUN_OK: c_int = 1;
const BZ_FLUSH_OK: c_int = 2;
const BZ_FINISH_OK: c_int = 3;
const BZ_STREAM_END: c_int = 4;
const BZ_SEQUENCE_ERROR: c_int = -1;
const BZ_PARAM_ERROR: c_int = -2;
const BZ_MEM_ERROR: c_int = -3;
const BZ_DATA_ERROR: c_int = -4;
const BZ_DATA_ERROR_MAGIC: c_int = -5;
const BZ_IO_ERROR: c_int = -6;
const BZ_UNEXPECTED_EOF: c_int = -7;
const BZ_CONFIG_ERROR: c_int = -9;

crate::stdlib::system_library::system_functions! {
    #[link(name = "bz2")]
    library = "libbz2", dlopen = x2_dlopen_bz2, variable = "X2_LIBBZ2_LIBRARY";
    fn BZ2_bzCompressInit(
        strm: *mut BzStream,
        block_size_100k: c_int,
        verbosity: c_int,
        work_factor: c_int,
    ) -> c_int;
    fn BZ2_bzCompress(strm: *mut BzStream, action: c_int) -> c_int;
    fn BZ2_bzCompressEnd(strm: *mut BzStream) -> c_int;
    fn BZ2_bzDecompressInit(strm: *mut BzStream, verbosity: c_int, small: c_int) -> c_int;
    fn BZ2_bzDecompress(strm: *mut BzStream) -> c_int;
    fn BZ2_bzDecompressEnd(strm: *mut BzStream) -> c_int;
}

/// Whether a libbzip2 result code is a success (`catch_bz2_error` returning 0).
const fn succeeded(code: c_int) -> bool {
    matches!(
        code,
        BZ_OK | BZ_RUN_OK | BZ_FLUSH_OK | BZ_FINISH_OK | BZ_STREAM_END
    )
}

/// `catch_bz2_error` for a failure code.
fn bz2_error(rt: &mut Rt, code: c_int) -> Raised {
    match code {
        BZ_CONFIG_ERROR => rt.raise(Exc::SystemError, "libbzip2 was not compiled correctly"),
        BZ_PARAM_ERROR => rt.raise(
            Exc::ValueError,
            "Internal error - invalid parameters passed to libbzip2",
        ),
        BZ_MEM_ERROR => rt.raise(Exc::MemoryError, ErrArg::Empty),
        BZ_DATA_ERROR | BZ_DATA_ERROR_MAGIC => rt.raise(Exc::OSError, "Invalid data stream"),
        BZ_IO_ERROR => rt.raise(Exc::OSError, "Unknown I/O error"),
        BZ_UNEXPECTED_EOF => rt.raise(
            Exc::EOFError,
            "Compressed file ended before the logical end-of-stream was detected",
        ),
        BZ_SEQUENCE_ERROR => rt.raise(
            Exc::RuntimeError,
            "Internal error - Invalid sequence of commands sent to libbzip2",
        ),
        _ => rt.raise(
            Exc::OSError,
            format!("Unrecognized error from libbzip2: {code}"),
        ),
    }
}

// ---- output buffer ----

/// Block sizes of CPython's `_BlocksOutputBuffer` (`pycore_blocks_output_buffer.h`).
const BLOCK_SIZES: [usize; 17] = [
    32 << 10,
    64 << 10,
    256 << 10,
    1 << 20,
    4 << 20,
    8 << 20,
    16 << 20,
    16 << 20,
    32 << 20,
    32 << 20,
    32 << 20,
    32 << 20,
    64 << 20,
    64 << 20,
    128 << 20,
    128 << 20,
    256 << 20,
];

/// The output of one compression call: a window that grows block by block, never beyond
/// `max_length` (CPython's `_BlocksOutputBuffer`).
pub(super) struct Output {
    data: Vec<u8>,
    end: usize,
    max: Option<usize>,
    blocks: usize,
}

impl Output {
    /// An output limited to `max` bytes when given, with its first block allocated.
    pub(super) fn new(max: Option<usize>) -> Self {
        let mut output = Self {
            data: Vec::new(),
            end: 0,
            max,
            blocks: 0,
        };
        output.grow();
        output
    }

    /// An unlimited output whose first block holds `size` bytes, the next blocks following
    /// the usual sequence (`_BlocksOutputBuffer_InitWithSize`); `None` when the first block
    /// cannot be allocated.
    pub(super) fn with_size(size: usize) -> Option<Self> {
        let mut data = Vec::new();
        data.try_reserve_exact(size).ok()?;
        Some(Self {
            data,
            end: size,
            max: None,
            blocks: 1,
        })
    }

    /// Adds the next block to the window (capped at the limit).
    pub(super) fn grow(&mut self) {
        let block = BLOCK_SIZES[self.blocks.min(BLOCK_SIZES.len() - 1)];
        self.blocks += 1;
        let block = self
            .max
            .map_or(block, |max| block.min(max.saturating_sub(self.end)));
        self.end += block;
        self.data.reserve_exact(self.end - self.data.len());
    }

    /// The free part of the window: where the library writes next, and how much.
    pub(super) fn window(&mut self) -> (*mut u8, usize) {
        let filled = self.data.len();
        (
            self.data.spare_capacity_mut().as_mut_ptr().cast(),
            self.end - filled,
        )
    }

    /// Records the bytes the library wrote: `left` bytes of the window are still free.
    ///
    /// # Safety
    /// The library initialized every byte of the window except the last `left`.
    pub(super) unsafe fn commit(&mut self, left: usize) {
        // SAFETY: the caller guarantees the bytes up to `end - left` are initialized, and
        // `end` never exceeds the reserved capacity.
        unsafe { self.data.set_len(self.end - left) };
    }

    /// Whether the window is full.
    pub(super) const fn full(&self) -> bool {
        self.data.len() == self.end
    }

    /// Whether the output reached `max_length` (`OutputBuffer_GetDataSize == max_length`).
    pub(super) fn at_limit(&self) -> bool {
        self.max == Some(self.data.len())
    }

    /// The bytes produced.
    pub(super) fn finish(self) -> Vec<u8> {
        self.data
    }
}

/// A `max_length` argument: negative means unlimited.
pub(super) fn max_length(rt: &mut Rt, value: Value) -> PyResult<Option<usize>> {
    let max = clinic::ssize(rt, value, -1)?;
    Ok(usize::try_from(max).ok())
}

// ---- BZ2Compressor ----

struct CompressorState {
    stream: Box<BzStream>,
    flushed: bool,
}

impl Drop for CompressorState {
    fn drop(&mut self) {
        // SAFETY: the stream was initialized by `BZ2_bzCompressInit` and is ended once.
        unsafe { BZ2_bzCompressEnd(&raw mut *self.stream) };
    }
}

struct Compressor {
    /// Held by every method that uses the stream (CPython's per-object `mutex`), which runs
    /// libbzip2 with the GIL released.
    lock: NativeMutex,
    state: RefCell<CompressorState>,
    /// The memory libbzip2 holds for the stream: 400 kB plus eight times the block size
    /// (`bzip2` manual, "Memory management"), charged to the collector so that dropped
    /// compressors are collected as promptly as CPython frees them.
    native: usize,
}

// SAFETY: the payload owns only libbzip2 state and Rust buffers; no GC references.
unsafe impl native::NativeObject for Compressor {
    fn external_bytes(&self) -> usize {
        self.native
    }
}

/// Bytes libbzip2 allocates for a decompressing stream once it has read a stream header:
/// 100 kB plus four times the largest block size (`bzip2` manual, "Memory management").
const DECOMPRESS_BYTES: usize = 100_000 + 4 * 900_000;

/// Positional arguments of a call with keyword names `names`.
fn positional(args: &[Value], names: Value) -> usize {
    args.len() - Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len)
}

/// `BZ2Compressor(compresslevel=9, /)`.
fn compressor_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let count = positional(args, names);
    if count != args.len() {
        return Err(rt.raise(Exc::TypeError, "BZ2Compressor() takes no keyword arguments"));
    }
    if count > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("BZ2Compressor expected at most 1 argument, got {count}"),
        ));
    }
    let level = clinic::c_int(rt, args.first().copied().unwrap_or(Value::MISSING), 9)?;
    if !(1..=9).contains(&level) {
        return Err(rt.raise(Exc::ValueError, "compresslevel must be between 1 and 9"));
    }
    let mut stream = Box::new(BzStream::new());
    // SAFETY: the stream is zeroed with the default allocator and stays boxed.
    let code = unsafe { BZ2_bzCompressInit(&raw mut *stream, level, 0, 0) };
    if !succeeded(code) {
        return Err(bz2_error(rt, code));
    }
    let state = CompressorState {
        stream,
        flushed: false,
    };
    let native = 400_000 + 8 * 100_000 * level.unsigned_abs() as usize;
    let ty = Gc::<Type>::downcast(class).expect("constructor receives its class");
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

fn compressor(value: &Value) -> &Compressor {
    native::get::<Compressor>(value).expect("method descriptor validates the receiver")
}

/// CPython's `compress()`: feeds `data` with `action` until the input is consumed
/// (`BZ_RUN`) or the stream ends (`BZ_FINISH`).
fn compress(stream: &mut BzStream, data: &[u8], action: c_int) -> Result<Vec<u8>, c_int> {
    let mut output = Output::new(None);
    let mut rest = data;
    stream.avail_in = 0;
    loop {
        if stream.avail_in == 0 && !rest.is_empty() {
            let chunk = rest.len().min(c_uint::MAX as usize);
            stream.next_in = rest.as_ptr().cast_mut().cast();
            stream.avail_in = chunk as c_uint;
            rest = &rest[chunk..];
        }
        if action == BZ_RUN && stream.avail_in == 0 {
            break;
        }
        if output.full() {
            output.grow();
        }
        let (next, available) = output.window();
        let available = available.min(c_uint::MAX as usize);
        stream.next_out = next.cast();
        stream.avail_out = available as c_uint;
        // SAFETY: `next_in`/`avail_in` describe live input and `next_out`/`avail_out` the
        // reserved, unwritten window.
        let code = unsafe { BZ2_bzCompress(stream, action) };
        let written = available - stream.avail_out as usize;
        let left = output.window().1 - written;
        // SAFETY: libbzip2 wrote exactly `written` bytes at the start of the window.
        unsafe { output.commit(left) };
        if !succeeded(code) {
            return Err(code);
        }
        if action == BZ_FINISH && code == BZ_STREAM_END {
            break;
        }
    }
    stream.next_in = ptr::null_mut();
    Ok(output.finish())
}

/// `BZ2Compressor.compress(data, /)`.
fn compress_method(rt: &mut Rt, this: Value, data: Value) -> PyResult<Value> {
    let held = HeldBytes::new(rt, data)?;
    let object = compressor(&this);
    let guard = object.lock.lock(rt);
    let result = {
        let mut state = object.state.borrow_mut();
        if state.flushed {
            Err(None)
        } else {
            // SAFETY: the object's lock is held until the closure returns, so no other
            // thread uses the stream; it holds no heap object.
            let stream = unsafe { Detached::new(&mut *state.stream) };
            let input = held.as_slice();
            release::released(rt, move || compress(stream.into_inner(), input, BZ_RUN))
                .map_err(Some)
        }
    };
    drop(guard);
    held.release(rt);
    finish_compress(rt, result, "Compressor has been flushed")
}

/// `BZ2Compressor.flush()`.
fn flush_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = compressor(&this);
    let _guard = object.lock.lock(rt);
    let result = {
        let mut state = object.state.borrow_mut();
        if state.flushed {
            Err(None)
        } else {
            state.flushed = true;
            // SAFETY: as in `compress_method`.
            let stream = unsafe { Detached::new(&mut *state.stream) };
            release::released(rt, move || compress(stream.into_inner(), &[], BZ_FINISH))
                .map_err(Some)
        }
    };
    finish_compress(rt, result, "Repeated call to flush()")
}

fn finish_compress(
    rt: &mut Rt,
    result: Result<Vec<u8>, Option<c_int>>,
    flushed: &'static str,
) -> PyResult<Value> {
    match result {
        Ok(output) => bytes::from_bytes(rt, &output),
        Err(None) => Err(rt.raise(Exc::ValueError, flushed)),
        Err(Some(code)) => Err(bz2_error(rt, code)),
    }
}

// ---- BZ2Decompressor ----

struct DecompressorState {
    stream: Box<BzStream>,
    /// A libbzip2 error made the stream unusable (`bzerror`).
    failed: bool,
    eof: bool,
    needs_input: bool,
    /// Input that was not consumed yet (CPython's `input_buffer`).
    pending: Vec<u8>,
    unused_data: Vec<u8>,
}

impl Drop for DecompressorState {
    fn drop(&mut self) {
        // SAFETY: the stream was initialized by `BZ2_bzDecompressInit` and is ended once.
        unsafe { BZ2_bzDecompressEnd(&raw mut *self.stream) };
    }
}

struct Decompressor {
    /// Held by every method that uses the state (CPython's per-object `mutex`), which runs
    /// libbzip2 with the GIL released.
    lock: NativeMutex,
    state: RefCell<DecompressorState>,
}

// SAFETY: the payload owns only libbzip2 state and Rust buffers; no GC references.
unsafe impl native::NativeObject for Decompressor {
    /// Buffered input plus libbzip2's tables once the stream header was read.
    fn external_bytes(&self) -> usize {
        let state = self.state.borrow();
        let started = state.stream.total_in_lo32 != 0 || state.stream.total_in_hi32 != 0;
        let native = if started { DECOMPRESS_BYTES } else { 0 };
        native + state.pending.capacity() + state.unused_data.capacity()
    }
}

/// `BZ2Decompressor()`.
fn decompressor_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let count = positional(args, names);
    if count != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            "BZ2Decompressor() takes no positional arguments",
        ));
    }
    if !args.is_empty() {
        return Err(rt.raise(
            Exc::TypeError,
            "BZ2Decompressor() takes no keyword arguments",
        ));
    }
    let mut stream = Box::new(BzStream::new());
    // SAFETY: the stream is zeroed with the default allocator and stays boxed.
    let code = unsafe { BZ2_bzDecompressInit(&raw mut *stream, 0, 0) };
    if !succeeded(code) {
        return Err(bz2_error(rt, code));
    }
    let state = DecompressorState {
        stream,
        failed: false,
        eof: false,
        needs_input: true,
        pending: Vec::new(),
        unused_data: Vec::new(),
    };
    let ty = Gc::<Type>::downcast(class).expect("constructor receives its class");
    native::alloc(
        rt,
        ty,
        Decompressor {
            lock: NativeMutex::new(),
            state: RefCell::new(state),
        },
    )
}

fn decompressor(value: &Value) -> &Decompressor {
    native::get::<Decompressor>(value).expect("method descriptor validates the receiver")
}

/// CPython's `decompress_buf`: decompresses `input` into at most `max` bytes, returning
/// the output and how much input was consumed.
fn decompress_buf(
    state: &mut DecompressorState,
    input: &[u8],
    max: Option<usize>,
) -> Result<(Vec<u8>, usize), c_int> {
    let stream = &mut *state.stream;
    let mut output = Output::new(max);
    let mut consumed = 0;
    loop {
        let chunk = (input.len() - consumed).min(c_uint::MAX as usize);
        stream.next_in = input[consumed..].as_ptr().cast_mut().cast();
        stream.avail_in = chunk as c_uint;
        let (next, available) = output.window();
        let available = available.min(c_uint::MAX as usize);
        stream.next_out = next.cast();
        stream.avail_out = available as c_uint;
        // SAFETY: the pointers describe live input and the reserved, unwritten window.
        let code = unsafe { BZ2_bzDecompress(stream) };
        consumed += chunk - stream.avail_in as usize;
        let written = available - stream.avail_out as usize;
        let left = output.window().1 - written;
        // SAFETY: libbzip2 wrote exactly `written` bytes at the start of the window.
        unsafe { output.commit(left) };
        stream.next_in = ptr::null_mut();
        if !succeeded(code) {
            state.failed = true;
            state.needs_input = false;
            return Err(code);
        }
        if code == BZ_STREAM_END {
            state.eof = true;
            break;
        } else if consumed == input.len() {
            break;
        } else if output.full() {
            if output.at_limit() {
                break;
            }
            output.grow();
        }
    }
    Ok((output.finish(), consumed))
}

/// CPython's `decompress`: prepends the pending input, decompresses, and keeps what is
/// left as pending input or `unused_data`.
fn decompress(
    state: &mut DecompressorState,
    data: &[u8],
    max: Option<usize>,
) -> Result<Vec<u8>, c_int> {
    let mut buffered = core::mem::take(&mut state.pending);
    let input: &[u8] = if buffered.is_empty() {
        data
    } else {
        buffered.extend_from_slice(data);
        &buffered
    };
    let (output, consumed) = decompress_buf(state, input, max)?;
    let rest = &input[consumed..];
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

static DECOMPRESS: Signature = Signature {
    name: "decompress",
    qualified: "BZ2Decompressor.decompress",
    params: &["data", "max_length"],
    positional_only: 0,
    positional: 2,
    required: 1,
};

/// The refusal of a decompressor that cannot run.
enum Refusal {
    Eof,
    Failed,
    Library(c_int),
}

/// `BZ2Decompressor.decompress(data, max_length=-1)`.
fn decompress_method(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, max] = clinic::bind(rt, &DECOMPRESS, args, names)?;
    let max = max_length(rt, max)?;
    let held = HeldBytes::new(rt, data)?;
    let object = decompressor(&this);
    let guard = object.lock.lock(rt);
    let result = {
        let mut borrowed = object.state.borrow_mut();
        if borrowed.eof {
            Err(Refusal::Eof)
        } else if borrowed.failed {
            Err(Refusal::Failed)
        } else {
            // SAFETY: the object's lock is held until the closure returns, so no other
            // thread uses the state; it holds no heap object.
            let state = unsafe { Detached::new(&mut *borrowed) };
            let input = held.as_slice();
            release::released(rt, move || decompress(state.into_inner(), input, max))
                .map_err(Refusal::Library)
        }
    };
    native::sync_external::<Decompressor>(rt, &this);
    drop(guard);
    held.release(rt);
    match result {
        Ok(output) => bytes::from_bytes(rt, &output),
        Err(Refusal::Eof) => Err(rt.raise(Exc::EOFError, "End of stream already reached")),
        Err(Refusal::Failed) => Err(rt.raise(
            Exc::ValueError,
            "Decompressor is unusable after a previous error",
        )),
        Err(Refusal::Library(code)) => Err(bz2_error(rt, code)),
    }
}

fn eof(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = decompressor(&this);
    let _guard = object.lock.lock(rt);
    Ok(Value::from_bool(object.state.borrow().eof))
}

fn needs_input(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = decompressor(&this);
    let _guard = object.lock.lock(rt);
    Ok(Value::from_bool(object.state.borrow().needs_input))
}

/// `unused_data`: empty until the end of the stream.
fn unused_data(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = decompressor(&this);
    let data = {
        let _guard = object.lock.lock(rt);
        let state = object.state.borrow();
        if state.eof {
            state.unused_data.clone()
        } else {
            Vec::new()
        }
    };
    bytes::from_bytes(rt, &data)
}

// ---- tables ----

/// `__doc__` of `compress()` (both modules).
pub(super) const COMPRESS_DOC: &str = "compress($self, data, /)\n--\n\nProvide data to the compressor object.\n\nReturns a chunk of compressed data if possible, or b'' otherwise.\n\nWhen you have finished providing data to the compressor, call the\nflush() method to finish the compression process.";
/// `__doc__` of `flush()` (both modules).
pub(super) const FLUSH_DOC: &str = "flush($self, /)\n--\n\nFinish the compression process.\n\nReturns the compressed data left in internal buffers.\n\nThe compressor object may not be used after this method is called.";
/// `__doc__` of `eof` (both modules).
pub(super) const EOF_DOC: &str = "True if the end-of-stream marker has been reached.";
/// `__doc__` of `needs_input` (both modules).
pub(super) const NEEDS_INPUT_DOC: &str =
    "True if more input is needed before more decompressed data can be produced.";
/// `__doc__` of `unused_data` (both modules).
pub(super) const UNUSED_DATA_DOC: &str = "Data found after the end of the compressed stream.";

const COMPRESSOR_DOC: &str = "BZ2Compressor(compresslevel=9, /)\n--\n\nCreate a compressor object for compressing data incrementally.\n\n  compresslevel\n    Compression level, as a number between 1 and 9.\n\nFor one-shot compression, use the compress() function instead.";
const DECOMPRESSOR_DOC: &str = "BZ2Decompressor()\n--\n\nCreate a decompressor object for decompressing data incrementally.\n\nFor one-shot decompression, use the decompress() function instead.";
const DECOMPRESS_DOC: &str = "decompress($self, /, data, max_length=-1)\n--\n\nDecompress *data*, returning uncompressed data as bytes.\n\nIf *max_length* is nonnegative, returns at most *max_length* bytes\nof decompressed data.  If this limit is reached and further output\ncan be produced, *self.needs_input* will be set to ``False``.  In\nthis case, the next call to *decompress()* may provide *data* as b''\nto obtain more of the output.\n\nIf all of the input data was decompressed and returned (either\nbecause this was less than *max_length* bytes, or because\n*max_length* was negative), *self.needs_input* will be set to True.\n\nAttempting to decompress data after the end of stream is reached\nraises an EOFError.  Any data found after the end of the stream is\nignored and saved in the unused_data attribute.";

static COMPRESSOR_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(compressor_new)),
    MethodDef::method("compress", NativeFn::OneArg(compress_method)).with_doc(COMPRESS_DOC),
    MethodDef::method("flush", NativeFn::NoArgs(flush_method)).with_doc(FLUSH_DOC),
];

static DECOMPRESSOR_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(decompressor_new)),
    MethodDef::method("decompress", NativeFn::Keywords(decompress_method)).with_doc(DECOMPRESS_DOC),
    MethodDef::getter("eof", eof).as_member().with_doc(EOF_DOC),
    MethodDef::getter("needs_input", needs_input)
        .as_member()
        .with_doc(NEEDS_INPUT_DOC),
    MethodDef::getter("unused_data", unused_data).with_doc(UNUSED_DATA_DOC),
];

/// Creates a non-subclassable native type of `module` once per interpreter.
pub(super) fn new_type(
    vm: &mut VmThread,
    key: &'static TypeKey,
    module: &'static str,
    name: &'static str,
    doc: &'static str,
    methods: &'static [MethodDef],
) -> PyResult<Value> {
    if let Some(ty) = vm.registered_type(key) {
        return Ok(ty.value(&vm.rt));
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name,
            module,
            doc: Some(doc),
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods,
        },
        &[],
    )?;
    vm.register_type(key, ty);
    Ok(ty.value(&vm.rt))
}

/// Creates `_bz2`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    // A missing library fails the import, as a missing dependency of CPython's extension does.
    #[cfg(x2_dlopen_bz2)]
    load_system_library()
        .map_err(|message| vm.rt.raise(objects::Exc::ImportError, message.to_owned()))?;
    let module = crate::module::new(vm, "_bz2")?;
    let compressor = new_type(
        vm,
        &COMPRESSOR_TYPE,
        "_bz2",
        "BZ2Compressor",
        COMPRESSOR_DOC,
        COMPRESSOR_METHODS,
    )?;
    crate::module::add(vm, module, "BZ2Compressor", compressor)?;
    let decompressor = new_type(
        vm,
        &DECOMPRESSOR_TYPE,
        "_bz2",
        "BZ2Decompressor",
        DECOMPRESSOR_DOC,
        DECOMPRESSOR_METHODS,
    )?;
    crate::module::add(vm, module, "BZ2Decompressor", decompressor)?;
    Ok(module)
}
