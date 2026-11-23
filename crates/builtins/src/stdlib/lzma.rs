//! `_lzma`: `LZMACompressor`, `LZMADecompressor` and the filter-property helpers over the
//! system liblzma (ADR 0049).
//!
//! A port of CPython 3.15's `Modules/_lzmamodule.c`: the same liblzma calls with the same
//! filter-specifier parsing, so compressed bytes (for the same liblzma), error mapping,
//! `max_length` handling, `check`, `needs_input`, `eof` and `unused_data` match.

use core::cell::RefCell;
use core::ffi::{c_int, c_uchar, c_void};
use core::ptr;

use abi::Value;
use objects::{
    BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Slot, Type, attribute,
    buffer, bytes, container, dict, int, intern, mro, native, number, string,
};
use vm::{TypeKey, VmThread};

use super::bz2;
use super::clinic::{self, Signature};
use super::compression::{self, Output};
use super::release::{self, Detached, HeldBytes, NativeMutex};

/// Registry identity of `_lzma.LZMACompressor`.
pub static COMPRESSOR_TYPE: TypeKey = TypeKey::new("_lzma.LZMACompressor");
/// Registry identity of `_lzma.LZMADecompressor`.
pub static DECOMPRESSOR_TYPE: TypeKey = TypeKey::new("_lzma.LZMADecompressor");
/// Registry identity of `_lzma.LZMAError`.
pub static ERROR_TYPE: TypeKey = TypeKey::new("_lzma.LZMAError");

// ---- liblzma (declarations of xz 5.x `lzma.h`, ABI-stable since 5.0) ----

/// `lzma_stream`; all-zero is `LZMA_STREAM_INIT`.
#[repr(C)]
struct LzmaStream {
    next_in: *const u8,
    avail_in: usize,
    total_in: u64,
    next_out: *mut u8,
    avail_out: usize,
    total_out: u64,
    allocator: *const c_void,
    internal: *mut c_void,
    reserved_ptr: [*mut c_void; 4],
    seek_pos: u64,
    reserved_int2: u64,
    reserved_int3: usize,
    reserved_int4: usize,
    reserved_enum: [c_int; 2],
}

impl LzmaStream {
    /// `LZMA_STREAM_INIT` with the default allocator.
    const fn new() -> Self {
        Self {
            next_in: ptr::null(),
            avail_in: 0,
            total_in: 0,
            next_out: ptr::null_mut(),
            avail_out: 0,
            total_out: 0,
            allocator: ptr::null(),
            internal: ptr::null_mut(),
            reserved_ptr: [ptr::null_mut(); 4],
            seek_pos: 0,
            reserved_int2: 0,
            reserved_int3: 0,
            reserved_int4: 0,
            reserved_enum: [0; 2],
        }
    }
}

/// `lzma_filter`.
#[repr(C)]
#[derive(Clone, Copy)]
struct LzmaFilter {
    id: u64,
    options: *mut c_void,
}

/// `lzma_options_lzma`.
#[repr(C)]
struct OptionsLzma {
    dict_size: u32,
    preset_dict: *const u8,
    preset_dict_size: u32,
    lc: u32,
    lp: u32,
    pb: u32,
    mode: u32,
    nice_len: u32,
    mf: u32,
    depth: u32,
    ext_flags: u32,
    ext_size_low: u32,
    ext_size_high: u32,
    reserved_int: [u32; 5],
    reserved_enum: [c_int; 4],
    reserved_ptr: [*mut c_void; 2],
}

/// `lzma_options_delta`.
#[repr(C)]
struct OptionsDelta {
    kind: c_int,
    dist: u32,
    reserved_int: [u32; 4],
    reserved_ptr: [*mut c_void; 2],
}

/// `lzma_options_bcj`.
#[repr(C)]
struct OptionsBcj {
    start_offset: u32,
}

const LZMA_OK: c_int = 0;
const LZMA_STREAM_END: c_int = 1;
const LZMA_NO_CHECK: c_int = 2;
const LZMA_UNSUPPORTED_CHECK: c_int = 3;
const LZMA_GET_CHECK: c_int = 4;
const LZMA_MEM_ERROR: c_int = 5;
const LZMA_MEMLIMIT_ERROR: c_int = 6;
const LZMA_FORMAT_ERROR: c_int = 7;
const LZMA_OPTIONS_ERROR: c_int = 8;
const LZMA_DATA_ERROR: c_int = 9;
const LZMA_BUF_ERROR: c_int = 10;
const LZMA_PROG_ERROR: c_int = 11;

const LZMA_RUN: c_int = 0;
const LZMA_FINISH: c_int = 3;

const LZMA_TELL_NO_CHECK: u32 = 0x01;
const LZMA_TELL_ANY_CHECK: u32 = 0x04;

const LZMA_VLI_UNKNOWN: u64 = u64::MAX;
const LZMA_FILTERS_MAX: usize = 4;

const FORMAT_AUTO: i32 = 0;
const FORMAT_XZ: i32 = 1;
const FORMAT_ALONE: i32 = 2;
const FORMAT_RAW: i32 = 3;

const CHECK_NONE: i32 = 0;
const CHECK_CRC32: i32 = 1;
const CHECK_CRC64: i32 = 4;
const CHECK_SHA256: i32 = 10;
const CHECK_ID_MAX: i32 = 15;
const CHECK_UNKNOWN: i32 = CHECK_ID_MAX + 1;

const FILTER_LZMA1: u64 = 0x4000_0000_0000_0001;
const FILTER_LZMA2: u64 = 0x21;
const FILTER_DELTA: u64 = 0x03;
const FILTER_X86: u64 = 0x04;
const FILTER_POWERPC: u64 = 0x05;
const FILTER_IA64: u64 = 0x06;
const FILTER_ARM: u64 = 0x07;
const FILTER_ARMTHUMB: u64 = 0x08;
const FILTER_SPARC: u64 = 0x09;

const PRESET_DEFAULT: u32 = 6;
const PRESET_EXTREME: u32 = 0x8000_0000;

crate::stdlib::system_library::system_functions! {
    #[link(name = "lzma")]
    library = "liblzma", dlopen = x2_dlopen_lzma, variable = "X2_LIBLZMA_LIBRARY";
    fn lzma_code(strm: *mut LzmaStream, action: c_int) -> c_int;
    fn lzma_end(strm: *mut LzmaStream);
    fn lzma_get_check(strm: *const LzmaStream) -> c_int;
    fn lzma_memusage(strm: *const LzmaStream) -> u64;
    fn lzma_easy_encoder_memusage(preset: u32) -> u64;
    fn lzma_raw_encoder_memusage(filters: *const LzmaFilter) -> u64;
    fn lzma_easy_encoder(strm: *mut LzmaStream, preset: u32, check: c_int) -> c_int;
    fn lzma_stream_encoder(
        strm: *mut LzmaStream,
        filters: *const LzmaFilter,
        check: c_int,
    ) -> c_int;
    fn lzma_alone_encoder(strm: *mut LzmaStream, options: *const OptionsLzma) -> c_int;
    fn lzma_raw_encoder(strm: *mut LzmaStream, filters: *const LzmaFilter) -> c_int;
    fn lzma_auto_decoder(strm: *mut LzmaStream, memlimit: u64, flags: u32) -> c_int;
    fn lzma_stream_decoder(strm: *mut LzmaStream, memlimit: u64, flags: u32) -> c_int;
    fn lzma_alone_decoder(strm: *mut LzmaStream, memlimit: u64) -> c_int;
    fn lzma_raw_decoder(strm: *mut LzmaStream, filters: *const LzmaFilter) -> c_int;
    fn lzma_lzma_preset(options: *mut OptionsLzma, preset: u32) -> c_uchar;
    fn lzma_check_is_supported(check: c_int) -> c_uchar;
    fn lzma_properties_size(size: *mut u32, filter: *const LzmaFilter) -> c_int;
    fn lzma_properties_encode(filter: *const LzmaFilter, props: *mut u8) -> c_int;
    fn lzma_properties_decode(
        filter: *mut LzmaFilter,
        allocator: *const c_void,
        props: *const u8,
        props_size: usize,
    ) -> c_int;
}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: native functions run on the runtime embedded in a `VmThread`.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("_lzma initialized")
}

/// `LZMAError(message)`.
fn lzma_error(rt: &mut Rt, message: impl Into<ErrArg>) -> Raised {
    let class = registered(rt, &ERROR_TYPE);
    rt.raise_class(class, message)
}

/// Whether a liblzma result is a success (`catch_lzma_error` returning 0).
const fn succeeded(code: c_int) -> bool {
    matches!(
        code,
        LZMA_OK | LZMA_GET_CHECK | LZMA_NO_CHECK | LZMA_STREAM_END
    )
}

/// `catch_lzma_error` for a failure code.
fn library_error(rt: &mut Rt, code: c_int) -> Raised {
    let message = match code {
        LZMA_UNSUPPORTED_CHECK => "Unsupported integrity check",
        LZMA_MEM_ERROR => return rt.raise(Exc::MemoryError, ErrArg::Empty),
        LZMA_MEMLIMIT_ERROR => "Memory usage limit exceeded",
        LZMA_FORMAT_ERROR => "Input format not supported by decoder",
        LZMA_OPTIONS_ERROR => "Invalid or unsupported options",
        LZMA_DATA_ERROR => "Corrupt input data",
        LZMA_BUF_ERROR => "Insufficient buffer space",
        LZMA_PROG_ERROR => "Internal error",
        _ => {
            return lzma_error(rt, format!("Unrecognized error from liblzma: {code}"));
        }
    };
    lzma_error(rt, message)
}

/// Raises for a failure code; success passes.
fn check(rt: &mut Rt, code: c_int) -> PyResult<()> {
    if succeeded(code) {
        Ok(())
    } else {
        Err(library_error(rt, code))
    }
}

// ---- integer converters ----

/// An unsigned C integer of `bits` bits (`_PyLong_UInt32_Converter` and friends):
/// `__index__`, no negatives, `OverflowError` naming `c_type` beyond the range.
fn unsigned(rt: &mut Rt, value: Value, bits: u32, c_type: &str) -> PyResult<u64> {
    let value = number::index(rt, value)?;
    if int::is_negative(value) {
        return Err(rt.raise(Exc::ValueError, "Cannot convert negative int"));
    }
    let wide = int::to_i64(value)
        .map(|small| small as u64)
        .or_else(|| int::with_big(value, |big| u64::try_from(big).ok()));
    match wide {
        Some(wide) if bits == 64 || wide >> bits == 0 => Ok(wide),
        _ => Err(rt.raise(
            Exc::OverflowError,
            format!("Python int too large for C {c_type}"),
        )),
    }
}

fn uint32(rt: &mut Rt, value: Value) -> PyResult<u32> {
    unsigned(rt, value, 32, "uint32_t").map(|value| value as u32)
}

/// An `lzma_vli` (a filter ID).
fn vli(rt: &mut Rt, value: Value) -> PyResult<u64> {
    unsigned(rt, value, 64, "lzma_vli")
}

// ---- filter specifiers ----

/// Parsed options of one filter, owned until liblzma has read them.
enum FilterOptions {
    Lzma(Box<OptionsLzma>),
    Delta(Box<OptionsDelta>),
    Bcj(Box<OptionsBcj>),
}

impl FilterOptions {
    fn pointer(&mut self) -> *mut c_void {
        match self {
            Self::Lzma(options) => (&raw mut **options).cast(),
            Self::Delta(options) => (&raw mut **options).cast(),
            Self::Bcj(options) => (&raw mut **options).cast(),
        }
    }
}

/// A parsed filter: its ID and options.
struct Filter {
    id: u64,
    options: FilterOptions,
}

/// A parsed chain, terminated for liblzma; the options live as long as the chain.
struct Chain {
    filters: Vec<Filter>,
    raw: [LzmaFilter; LZMA_FILTERS_MAX + 1],
}

impl Chain {
    fn new(mut filters: Vec<Filter>) -> Self {
        let mut raw = [LzmaFilter {
            id: LZMA_VLI_UNKNOWN,
            options: ptr::null_mut(),
        }; LZMA_FILTERS_MAX + 1];
        for (slot, filter) in raw.iter_mut().zip(&mut filters) {
            *slot = LzmaFilter {
                id: filter.id,
                options: filter.options.pointer(),
            };
        }
        Self { filters, raw }
    }

    const fn as_ptr(&self) -> *const LzmaFilter {
        self.raw.as_ptr()
    }
}

/// `PyMapping_GetOptionalItemString`: `mapping[key]`, `None` on `KeyError`.
fn optional_item(rt: &mut Rt, mapping: Value, key: &'static str) -> PyResult<Option<Value>> {
    let key = intern::intern_static(rt, key)?;
    match container::getitem(rt, mapping, key) {
        Ok(value) => Ok(Some(value)),
        Err(raised) => {
            if rt.catch(Exc::KeyError) {
                Ok(None)
            } else {
                Err(raised)
            }
        }
    }
}

/// `PyArg_ParseTupleAndKeywords(empty, spec, ...)` over a filter specifier: `spec` must be a
/// dict whose string keys are all in `names`; `set` converts each value. Every failure is
/// `None` (the caller replaces the error with its own `ValueError`).
fn keywords(
    rt: &mut Rt,
    spec: Value,
    names: &[&str],
    mut set: impl FnMut(&mut Rt, &str, Value) -> PyResult<()>,
) -> Option<()> {
    let dict_type = rt.ty(BuiltinType::Dict);
    if !mro::is_subtype(rt.type_of(spec), dict_type) {
        return None;
    }
    let table = dict::storage(spec)?;
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(table, &mut cursor) {
        let key = Gc::<string::Str>::downcast(key)?.to_string();
        if !names.contains(&key.as_str()) {
            return None;
        }
        set(rt, &key, value).ok()?;
    }
    Some(())
}

/// Replaces the pending error of a failed specifier parse with `ValueError(message)`.
fn invalid(rt: &mut Rt, message: &'static str) -> Raised {
    rt.clear_exception();
    rt.raise(Exc::ValueError, message)
}

/// `parse_filter_spec_lzma`.
fn parse_lzma(rt: &mut Rt, spec: Value) -> PyResult<FilterOptions> {
    let preset = match optional_item(rt, spec, "preset")? {
        Some(value) => uint32(rt, value)?,
        None => PRESET_DEFAULT,
    };
    let mut options = preset_options(rt, preset)?;
    let parsed = keywords(
        rt,
        spec,
        &[
            "id",
            "preset",
            "dict_size",
            "lc",
            "lp",
            "pb",
            "mode",
            "nice_len",
            "mf",
            "depth",
        ],
        |rt, name, value| {
            let field = match name {
                "dict_size" => &mut options.dict_size,
                "lc" => &mut options.lc,
                "lp" => &mut options.lp,
                "pb" => &mut options.pb,
                "mode" => &mut options.mode,
                "nice_len" => &mut options.nice_len,
                "mf" => &mut options.mf,
                "depth" => &mut options.depth,
                _ => return Ok(()),
            };
            *field = uint32(rt, value)?;
            Ok(())
        },
    );
    if parsed.is_none() {
        return Err(invalid(rt, "Invalid filter specifier for LZMA filter"));
    }
    Ok(FilterOptions::Lzma(options))
}

/// `lzma_lzma_preset`: LZMA options for `preset`, `LZMAError` when it is invalid.
fn preset_options(rt: &mut Rt, preset: u32) -> PyResult<Box<OptionsLzma>> {
    let mut options = Box::new(OptionsLzma {
        dict_size: 0,
        preset_dict: ptr::null(),
        preset_dict_size: 0,
        lc: 0,
        lp: 0,
        pb: 0,
        mode: 0,
        nice_len: 0,
        mf: 0,
        depth: 0,
        ext_flags: 0,
        ext_size_low: 0,
        ext_size_high: 0,
        reserved_int: [0; 5],
        reserved_enum: [0; 4],
        reserved_ptr: [ptr::null_mut(); 2],
    });
    // SAFETY: the options struct has liblzma's layout and is writable.
    if unsafe { lzma_lzma_preset(&raw mut *options, preset) } != 0 {
        return Err(lzma_error(
            rt,
            format!("Invalid compression preset: {preset}"),
        ));
    }
    Ok(options)
}

/// `parse_filter_spec_delta`.
fn parse_delta(rt: &mut Rt, spec: Value) -> PyResult<FilterOptions> {
    let mut dist = 1;
    let parsed = keywords(rt, spec, &["id", "dist"], |rt, name, value| {
        if name == "dist" {
            dist = uint32(rt, value)?;
        }
        Ok(())
    });
    if parsed.is_none() {
        return Err(invalid(rt, "Invalid filter specifier for delta filter"));
    }
    Ok(FilterOptions::Delta(Box::new(OptionsDelta {
        kind: 0,
        dist,
        reserved_int: [0; 4],
        reserved_ptr: [ptr::null_mut(); 2],
    })))
}

/// `parse_filter_spec_bcj`.
fn parse_bcj(rt: &mut Rt, spec: Value) -> PyResult<FilterOptions> {
    let mut start_offset = 0;
    let parsed = keywords(rt, spec, &["id", "start_offset"], |rt, name, value| {
        if name == "start_offset" {
            start_offset = uint32(rt, value)?;
        }
        Ok(())
    });
    if parsed.is_none() {
        return Err(invalid(rt, "Invalid filter specifier for BCJ filter"));
    }
    Ok(FilterOptions::Bcj(Box::new(OptionsBcj { start_offset })))
}

/// `lzma_filter_converter`: one filter specifier (a dict with an `"id"` entry).
fn parse_filter(rt: &mut Rt, spec: Value) -> PyResult<Filter> {
    if rt.type_of(spec).slot(Slot::GetItem).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            "Filter specifier must be a dict or dict-like object",
        ));
    }
    let Some(id) = optional_item(rt, spec, "id")? else {
        return Err(rt.raise(
            Exc::ValueError,
            "Filter specifier must have an \"id\" entry",
        ));
    };
    let id = vli(rt, id)?;
    let options = match id {
        FILTER_LZMA1 | FILTER_LZMA2 => parse_lzma(rt, spec)?,
        FILTER_DELTA => parse_delta(rt, spec)?,
        FILTER_X86 | FILTER_POWERPC | FILTER_IA64 | FILTER_ARM | FILTER_ARMTHUMB | FILTER_SPARC => {
            parse_bcj(rt, spec)?
        }
        _ => {
            return Err(rt.raise(Exc::ValueError, format!("Invalid filter ID: {id}")));
        }
    };
    Ok(Filter { id, options })
}

/// `PySequence_Length`: dicts are mappings, not sequences.
fn sequence_length(rt: &mut Rt, value: Value) -> PyResult<usize> {
    if dict::storage(value).is_some() {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{} is not a sequence", rt.type_name(value)),
        ));
    }
    container::len(rt, value)
}

/// `parse_filter_chain_spec`: a sequence of at most four filter specifiers.
fn parse_chain(rt: &mut Rt, specs: Value) -> PyResult<Chain> {
    let count = sequence_length(rt, specs)?;
    if count > LZMA_FILTERS_MAX {
        return Err(rt.raise(
            Exc::ValueError,
            format!("Too many filters - liblzma supports a maximum of {LZMA_FILTERS_MAX}"),
        ));
    }
    let mut filters = Vec::with_capacity(count);
    for index in 0..count {
        let key = Value::int(index as i64).expect("small index");
        let spec = container::getitem(rt, specs, key)?;
        filters.push(parse_filter(rt, spec)?);
    }
    Ok(Chain::new(filters))
}

/// `build_filter_spec`: the dict for a decoded filter.
fn build_spec(rt: &mut Rt, filter: &LzmaFilter) -> PyResult<Value> {
    let spec = dict::new(rt)?;
    let mut fields: Vec<(&'static str, u64)> = vec![("id", filter.id)];
    match filter.id {
        FILTER_LZMA1 => {
            // SAFETY: liblzma decoded LZMA1 properties into `lzma_options_lzma`.
            let options = unsafe { &*filter.options.cast::<OptionsLzma>() };
            fields.extend([
                ("lc", u64::from(options.lc)),
                ("lp", u64::from(options.lp)),
                ("pb", u64::from(options.pb)),
                ("dict_size", u64::from(options.dict_size)),
            ]);
        }
        FILTER_LZMA2 => {
            // SAFETY: liblzma decoded LZMA2 properties into `lzma_options_lzma`.
            let options = unsafe { &*filter.options.cast::<OptionsLzma>() };
            fields.push(("dict_size", u64::from(options.dict_size)));
        }
        FILTER_DELTA => {
            // SAFETY: liblzma decoded delta properties into `lzma_options_delta`.
            let options = unsafe { &*filter.options.cast::<OptionsDelta>() };
            fields.push(("dist", u64::from(options.dist)));
        }
        FILTER_X86 | FILTER_POWERPC | FILTER_IA64 | FILTER_ARM | FILTER_ARMTHUMB | FILTER_SPARC => {
            if !filter.options.is_null() {
                // SAFETY: non-null BCJ options are an `lzma_options_bcj`.
                let options = unsafe { &*filter.options.cast::<OptionsBcj>() };
                fields.push(("start_offset", u64::from(options.start_offset)));
            }
        }
        id => {
            return Err(rt.raise(Exc::ValueError, format!("Invalid filter ID: {id}")));
        }
    }
    let table = Gc::<dict::Dict>::exact(spec).expect("new dict");
    for (name, value) in fields {
        let key = intern::intern_static(rt, name)?;
        let value = int::from_i128(rt, i128::from(value))?;
        dict::setitem(rt, table, key, value)?;
    }
    Ok(spec)
}

// ---- LZMACompressor ----

struct CompressorState {
    stream: Box<LzmaStream>,
    flushed: bool,
}

impl Drop for CompressorState {
    fn drop(&mut self) {
        // SAFETY: the stream is `LZMA_STREAM_INIT` or initialized by an encoder; ended once.
        unsafe { lzma_end(&raw mut *self.stream) };
    }
}

struct Compressor {
    /// Held by every method that uses the stream (CPython's per-object `mutex`), which runs
    /// liblzma with the GIL released.
    lock: NativeMutex,
    state: RefCell<CompressorState>,
    /// liblzma's memory for the encoder (`lzma_*_encoder_memusage`; encoders do not report
    /// `lzma_memusage`).
    native: usize,
}

// SAFETY: the payload owns only liblzma state and Rust buffers; no GC references.
unsafe impl native::NativeObject for Compressor {
    /// liblzma's memory for the encoder (tens of megabytes at the default preset), charged to
    /// the collector so that dropped compressors are collected as promptly as CPython frees
    /// them.
    fn external_bytes(&self) -> usize {
        self.native
    }
}

/// A memory figure of liblzma; `u64::MAX` (an invalid configuration) counts as nothing.
fn usage_bytes(usage: u64) -> usize {
    if usage == u64::MAX {
        0
    } else {
        usize::try_from(usage).unwrap_or(usize::MAX)
    }
}

/// The memory liblzma currently holds for a decoding `stream` (`lzma_memusage`).
fn stream_bytes(stream: &LzmaStream) -> usize {
    // SAFETY: a pure query of a stream that is initialized or `LZMA_STREAM_INIT` (then 0);
    // the caller holds the object's lock or is its only user.
    usage_bytes(unsafe { lzma_memusage(stream) })
}

static COMPRESSOR_NEW: Signature = Signature {
    name: "LZMACompressor",
    qualified: "LZMACompressor",
    params: &["format", "check", "preset", "filters"],
    positional_only: 0,
    positional: 4,
    required: 0,
};

/// An optional object argument: absent is `None`.
const fn object_or_none(value: Value) -> Value {
    if value.is_missing() {
        Value::NONE
    } else {
        value
    }
}

/// `LZMACompressor(format=FORMAT_XZ, check=-1, preset=None, filters=None)`.
fn compressor_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [format, check_id, preset, filters] = clinic::bind(rt, &COMPRESSOR_NEW, args, names)?;
    let format = clinic::c_int(rt, format, FORMAT_XZ)?;
    let mut check_id = clinic::c_int(rt, check_id, -1)?;
    let preset = object_or_none(preset);
    let filters = object_or_none(filters);
    if format != FORMAT_XZ && check_id != -1 && check_id != CHECK_NONE {
        return Err(rt.raise(
            Exc::ValueError,
            "Integrity checks are only supported by FORMAT_XZ",
        ));
    }
    if !preset.is_none() && !filters.is_none() {
        return Err(rt.raise(
            Exc::ValueError,
            "Cannot specify both preset and filter chain",
        ));
    }
    let preset = if preset.is_none() {
        PRESET_DEFAULT
    } else {
        uint32(rt, preset)?
    };
    let mut stream = Box::new(LzmaStream::new());
    let usage;
    let code = match format {
        FORMAT_XZ => {
            if check_id == -1 {
                check_id = CHECK_CRC64;
            }
            if filters.is_none() {
                // SAFETY: a pure query of the library.
                usage = unsafe { lzma_easy_encoder_memusage(preset) };
                // SAFETY: the stream is `LZMA_STREAM_INIT` and boxed.
                unsafe { lzma_easy_encoder(&raw mut *stream, preset, check_id) }
            } else {
                let chain = parse_chain(rt, filters)?;
                // SAFETY: the chain is terminated and its options outlive the calls.
                unsafe {
                    usage = lzma_raw_encoder_memusage(chain.as_ptr());
                    lzma_stream_encoder(&raw mut *stream, chain.as_ptr(), check_id)
                }
            }
        }
        FORMAT_ALONE => {
            if filters.is_none() {
                let options = preset_options(rt, preset)?;
                // SAFETY: a pure query of the library.
                usage = unsafe { lzma_easy_encoder_memusage(preset) };
                // SAFETY: the options are initialized by `lzma_lzma_preset`.
                unsafe { lzma_alone_encoder(&raw mut *stream, &raw const *options) }
            } else {
                let mut chain = parse_chain(rt, filters)?;
                let single = chain.filters.len() == 1 && chain.filters[0].id == FILTER_LZMA1;
                if !single {
                    return Err(rt.raise(
                        Exc::ValueError,
                        "Invalid filter chain for FORMAT_ALONE - must be a single LZMA1 filter",
                    ));
                }
                let options = chain.filters[0].options.pointer().cast::<OptionsLzma>();
                // SAFETY: the chain is terminated and its options outlive the calls; an LZMA1
                // filter's options are an `lzma_options_lzma`.
                unsafe {
                    usage = lzma_raw_encoder_memusage(chain.as_ptr());
                    lzma_alone_encoder(&raw mut *stream, options)
                }
            }
        }
        FORMAT_RAW => {
            if filters.is_none() {
                return Err(rt.raise(Exc::ValueError, "Must specify filters for FORMAT_RAW"));
            }
            let chain = parse_chain(rt, filters)?;
            // SAFETY: the chain is terminated and its options outlive the calls.
            unsafe {
                usage = lzma_raw_encoder_memusage(chain.as_ptr());
                lzma_raw_encoder(&raw mut *stream, chain.as_ptr())
            }
        }
        _ => {
            return Err(rt.raise(
                Exc::ValueError,
                format!("Invalid container format: {format}"),
            ));
        }
    };
    let state = CompressorState {
        stream,
        flushed: false,
    };
    check(rt, code)?;
    let ty = Gc::<Type>::downcast(class).expect("constructor receives its class");
    native::alloc(
        rt,
        ty,
        Compressor {
            lock: NativeMutex::new(),
            state: RefCell::new(state),
            native: usage_bytes(usage),
        },
    )
}

fn compressor(value: &Value) -> &Compressor {
    native::get::<Compressor>(value).expect("method descriptor validates the receiver")
}

/// CPython's `compress()`: runs `action` over `data` until the input is consumed
/// (`LZMA_RUN`) or the stream ends (`LZMA_FINISH`).
fn compress(stream: &mut LzmaStream, data: &[u8], action: c_int) -> Result<Vec<u8>, c_int> {
    let mut output = Output::new(None);
    stream.next_in = data.as_ptr();
    stream.avail_in = data.len();
    loop {
        let (next, available) = output.window();
        stream.next_out = next;
        stream.avail_out = available;
        // SAFETY: the pointers describe live input and the reserved, unwritten window.
        let mut code = unsafe { lzma_code(stream, action) };
        // SAFETY: liblzma wrote the window except its last `avail_out` bytes.
        unsafe { output.commit(stream.avail_out) };
        if code == LZMA_BUF_ERROR && data.is_empty() && stream.avail_out > 0 {
            code = LZMA_OK;
        }
        if !succeeded(code) {
            stream.next_in = ptr::null();
            return Err(code);
        }
        if (action == LZMA_RUN && stream.avail_in == 0)
            || (action == LZMA_FINISH && code == LZMA_STREAM_END)
        {
            break;
        } else if output.full() {
            output.grow();
        }
    }
    stream.next_in = ptr::null();
    Ok(output.finish())
}

/// `LZMACompressor.compress(data, /)`.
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
            release::released(rt, move || compress(stream.into_inner(), input, LZMA_RUN))
                .map_err(Some)
        }
    };
    drop(guard);
    held.release(rt);
    finish_compress(rt, result, "Compressor has been flushed")
}

/// `LZMACompressor.flush()`.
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
            release::released(rt, move || compress(stream.into_inner(), &[], LZMA_FINISH))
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
        Err(Some(code)) => Err(library_error(rt, code)),
    }
}

// ---- LZMADecompressor ----

struct DecompressorState {
    stream: Box<LzmaStream>,
    check: i32,
    eof: bool,
    needs_input: bool,
    /// Input that was not consumed yet (CPython's `input_buffer`).
    pending: Vec<u8>,
    unused_data: Vec<u8>,
}

impl Drop for DecompressorState {
    fn drop(&mut self) {
        // SAFETY: the stream is `LZMA_STREAM_INIT` or initialized by a decoder; ended once.
        unsafe { lzma_end(&raw mut *self.stream) };
    }
}

struct Decompressor {
    /// Held by every method that uses the state (CPython's per-object `mutex`), which runs
    /// liblzma with the GIL released.
    lock: NativeMutex,
    state: RefCell<DecompressorState>,
}

// SAFETY: the payload owns only liblzma state and Rust buffers; no GC references.
unsafe impl native::NativeObject for Decompressor {
    /// Buffered input plus liblzma's memory, which grows once the stream header was read.
    fn external_bytes(&self) -> usize {
        let state = self.state.borrow();
        stream_bytes(&state.stream) + state.pending.capacity() + state.unused_data.capacity()
    }
}

static DECOMPRESSOR_NEW: Signature = Signature {
    name: "LZMADecompressor",
    qualified: "LZMADecompressor",
    params: &["format", "memlimit", "filters"],
    positional_only: 0,
    positional: 3,
    required: 0,
};

/// `LZMADecompressor(format=FORMAT_AUTO, memlimit=None, filters=None)`.
fn decompressor_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [format, memlimit, filters] = clinic::bind(rt, &DECOMPRESSOR_NEW, args, names)?;
    let format = clinic::c_int(rt, format, FORMAT_AUTO)?;
    let memlimit = object_or_none(memlimit);
    let filters = object_or_none(filters);
    let limit = if memlimit.is_none() {
        u64::MAX
    } else {
        if format == FORMAT_RAW {
            return Err(rt.raise(
                Exc::ValueError,
                "Cannot specify memory limit with FORMAT_RAW",
            ));
        }
        unsigned(rt, memlimit, 64, "uint64_t")?
    };
    if format == FORMAT_RAW && filters.is_none() {
        return Err(rt.raise(Exc::ValueError, "Must specify filters for FORMAT_RAW"));
    } else if format != FORMAT_RAW && !filters.is_none() {
        return Err(rt.raise(
            Exc::ValueError,
            "Cannot specify filters except with FORMAT_RAW",
        ));
    }
    let flags = LZMA_TELL_ANY_CHECK | LZMA_TELL_NO_CHECK;
    let mut stream = Box::new(LzmaStream::new());
    let mut check_id = CHECK_UNKNOWN;
    let code = match format {
        // SAFETY: the stream is `LZMA_STREAM_INIT` and boxed.
        FORMAT_AUTO => unsafe { lzma_auto_decoder(&raw mut *stream, limit, flags) },
        // SAFETY: the stream is `LZMA_STREAM_INIT` and boxed.
        FORMAT_XZ => unsafe { lzma_stream_decoder(&raw mut *stream, limit, flags) },
        FORMAT_ALONE => {
            check_id = CHECK_NONE;
            // SAFETY: the stream is `LZMA_STREAM_INIT` and boxed.
            unsafe { lzma_alone_decoder(&raw mut *stream, limit) }
        }
        FORMAT_RAW => {
            check_id = CHECK_NONE;
            let chain = parse_chain(rt, filters)?;
            // SAFETY: the chain is terminated and its options outlive the call.
            unsafe { lzma_raw_decoder(&raw mut *stream, chain.as_ptr()) }
        }
        _ => {
            return Err(rt.raise(
                Exc::ValueError,
                format!("Invalid container format: {format}"),
            ));
        }
    };
    let state = DecompressorState {
        stream,
        check: check_id,
        eof: false,
        needs_input: true,
        pending: Vec::new(),
        unused_data: Vec::new(),
    };
    check(rt, code)?;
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

/// CPython's `decompress_buf`: decompresses `input` into at most `max` bytes; returns the
/// output, the input consumed and whether the output window ended full.
fn decompress_buf(
    state: &mut DecompressorState,
    input: &[u8],
    max: Option<usize>,
) -> Result<(Vec<u8>, usize, bool), c_int> {
    let stream = &mut *state.stream;
    let mut output = Output::new(max);
    stream.next_in = input.as_ptr();
    stream.avail_in = input.len();
    let result = loop {
        let (next, available) = output.window();
        stream.next_out = next;
        stream.avail_out = available;
        // SAFETY: the pointers describe live input and the reserved, unwritten window.
        let mut code = unsafe { lzma_code(stream, LZMA_RUN) };
        // SAFETY: liblzma wrote the window except its last `avail_out` bytes.
        unsafe { output.commit(stream.avail_out) };
        if code == LZMA_BUF_ERROR && stream.avail_in == 0 && stream.avail_out > 0 {
            code = LZMA_OK;
        }
        if !succeeded(code) {
            break Err(code);
        }
        if code == LZMA_GET_CHECK || code == LZMA_NO_CHECK {
            // SAFETY: the stream is an initialized decoder.
            state.check = unsafe { lzma_get_check(stream) };
        }
        if code == LZMA_STREAM_END {
            state.eof = true;
            break Ok(());
        } else if output.full() {
            if output.at_limit() {
                break Ok(());
            }
            output.grow();
        } else if stream.avail_in == 0 {
            break Ok(());
        }
    };
    let consumed = input.len() - stream.avail_in;
    let full = output.full();
    stream.next_in = ptr::null();
    stream.avail_in = 0;
    result.map(|()| (output.finish(), consumed, full))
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
    let (output, consumed, full) = decompress_buf(state, input, max)?;
    let rest = &input[consumed..];
    if state.eof {
        state.needs_input = false;
        if !rest.is_empty() {
            state.unused_data = rest.to_vec();
        }
    } else if rest.is_empty() {
        // A full window may hide output the decoder still holds.
        state.needs_input = !full;
    } else {
        state.needs_input = false;
        state.pending = rest.to_vec();
    }
    Ok(output)
}

static DECOMPRESS: Signature = Signature {
    name: "decompress",
    qualified: "LZMADecompressor.decompress",
    params: &["data", "max_length"],
    positional_only: 0,
    positional: 2,
    required: 1,
};

/// `LZMADecompressor.decompress(data, max_length=-1)`.
fn decompress_method(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, max] = clinic::bind(rt, &DECOMPRESS, args, names)?;
    let max = compression::max_length(rt, max)?;
    let held = HeldBytes::new(rt, data)?;
    let object = decompressor(&this);
    let guard = object.lock.lock(rt);
    let result = {
        let mut borrowed = object.state.borrow_mut();
        if borrowed.eof {
            Err(None)
        } else {
            // SAFETY: the object's lock is held until the closure returns, so no other
            // thread uses the state; it holds no heap object.
            let state = unsafe { Detached::new(&mut *borrowed) };
            let input = held.as_slice();
            release::released(rt, move || decompress(state.into_inner(), input, max)).map_err(Some)
        }
    };
    native::sync_external::<Decompressor>(rt, &this);
    drop(guard);
    held.release(rt);
    match result {
        Ok(output) => bytes::from_bytes(rt, &output),
        Err(None) => Err(rt.raise(Exc::EOFError, "Already at end of stream")),
        Err(Some(code)) => Err(library_error(rt, code)),
    }
}

fn check_getter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = decompressor(&this);
    let check_id = {
        let _guard = object.lock.lock(rt);
        object.state.borrow().check
    };
    Ok(Value::int(i64::from(check_id)).expect("small check ID"))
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

// ---- module functions ----

/// `is_check_supported(check_id, /)`.
fn is_check_supported(rt: &mut Rt, _: Value, check_id: Value) -> PyResult<Value> {
    let check_id = clinic::c_int(rt, check_id, 0)?;
    // SAFETY: a pure query on any integer.
    let supported = unsafe { lzma_check_is_supported(check_id) } != 0;
    Ok(Value::from_bool(supported))
}

/// `_encode_filter_properties(filter, /)`.
fn encode_filter_properties(rt: &mut Rt, _: Value, spec: Value) -> PyResult<Value> {
    let mut filter = parse_filter(rt, spec)?;
    let raw = LzmaFilter {
        id: filter.id,
        options: filter.options.pointer(),
    };
    let mut size: u32 = 0;
    // SAFETY: the filter's options are parsed and live.
    let code = unsafe { lzma_properties_size(&raw mut size, &raw const raw) };
    check(rt, code)?;
    let mut encoded = vec![0_u8; size as usize];
    // SAFETY: the buffer holds the `size` bytes liblzma reported.
    let code = unsafe { lzma_properties_encode(&raw const raw, encoded.as_mut_ptr()) };
    check(rt, code)?;
    bytes::from_bytes(rt, &encoded)
}

/// `_decode_filter_properties(filter_id, encoded_props, /)`.
fn decode_filter_properties(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = vli(rt, args[0])?;
    let mut filter = LzmaFilter {
        id,
        options: ptr::null_mut(),
    };
    let code = buffer::with_bytes(rt, args[1], |props| {
        // SAFETY: `props` is live for the call; liblzma allocates the options with malloc.
        unsafe { lzma_properties_decode(&raw mut filter, ptr::null(), props.as_ptr(), props.len()) }
    })?;
    check(rt, code)?;
    let result = build_spec(rt, &filter);
    // SAFETY: the options were allocated by liblzma's default allocator (malloc).
    unsafe { libc::free(filter.options) };
    result
}

// ---- tables ----

const COMPRESSOR_DOC: &str = "LZMACompressor(format=FORMAT_XZ, check=-1, preset=None, filters=None)\n\nCreate a compressor object for compressing data incrementally.\n\nformat specifies the container format to use for the output. This can\nbe FORMAT_XZ (default), FORMAT_ALONE, or FORMAT_RAW.\n\ncheck specifies the integrity check to use. For FORMAT_XZ, the default\nis CHECK_CRC64. FORMAT_ALONE and FORMAT_RAW do not support integrity\nchecks; for these formats, check must be omitted, or be CHECK_NONE.\n\nThe settings used by the compressor can be specified either as a\npreset compression level (with the 'preset' argument), or in detail\nas a custom filter chain (with the 'filters' argument). For FORMAT_XZ\nand FORMAT_ALONE, the default is to use the PRESET_DEFAULT preset\nlevel. For FORMAT_RAW, the caller must always specify a filter chain;\nthe raw compressor does not support preset compression levels.\n\npreset (if provided) should be an integer in the range 0-9, optionally\nOR-ed with the constant PRESET_EXTREME.\n\nfilters (if provided) should be a sequence of dicts. Each dict should\nhave an entry for \"id\" indicating the ID of the filter, plus\nadditional entries for options to the filter.\n\nFor one-shot compression, use the compress() function instead.\n";
const DECOMPRESSOR_DOC: &str = "LZMADecompressor(format=FORMAT_AUTO, memlimit=None, filters=None)\n--\n\nCreate a decompressor object for decompressing data incrementally.\n\n  format\n    Specifies the container format of the input stream.  If this is\n    FORMAT_AUTO (the default), the decompressor will automatically detect\n    whether the input is FORMAT_XZ or FORMAT_ALONE.  Streams created with\n    FORMAT_RAW cannot be autodetected.\n  memlimit\n    Limit the amount of memory used by the decompressor.  This will cause\n    decompression to fail if the input cannot be decompressed within the\n    given limit.\n  filters\n    A custom filter chain.  This argument is required for FORMAT_RAW, and\n    not accepted with any other format.  When provided, this should be a\n    sequence of dicts, each indicating the ID and options for a single\n    filter.\n\nFor one-shot decompression, use the decompress() function instead.";
const DECOMPRESS_DOC: &str = "decompress($self, /, data, max_length=-1)\n--\n\nDecompress *data*, returning uncompressed data as bytes.\n\nIf *max_length* is nonnegative, returns at most *max_length* bytes\nof decompressed data. If this limit is reached and further output\ncan be produced, *self.needs_input* will be set to ``False``.  In\nthis case, the next call to *decompress()* may provide *data* as b''\nto obtain more of the output.\n\nIf all of the input data was decompressed and returned (either\nbecause this was less than *max_length* bytes, or because\n*max_length* was negative), *self.needs_input* will be set to True.\n\nAttempting to decompress data after the end of stream is reached\nraises an EOFError.  Any data found after the end of the stream is\nignored and saved in the unused_data attribute.";

static COMPRESSOR_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(compressor_new)),
    MethodDef::method("compress", NativeFn::OneArg(compress_method)).with_doc(bz2::COMPRESS_DOC),
    MethodDef::method("flush", NativeFn::NoArgs(flush_method)).with_doc(bz2::FLUSH_DOC),
];

static DECOMPRESSOR_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(decompressor_new)),
    MethodDef::method("decompress", NativeFn::Keywords(decompress_method)).with_doc(DECOMPRESS_DOC),
    MethodDef::getter("check", check_getter)
        .as_member()
        .with_doc("ID of the integrity check used by the input stream."),
    MethodDef::getter("eof", eof)
        .as_member()
        .with_doc(bz2::EOF_DOC),
    MethodDef::getter("needs_input", needs_input)
        .as_member()
        .with_doc(bz2::NEEDS_INPUT_DOC),
    MethodDef::getter("unused_data", unused_data).with_doc(bz2::UNUSED_DATA_DOC),
];

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("is_check_supported", NativeFn::OneArg(is_check_supported)),
    MethodDef::method(
        "_encode_filter_properties",
        NativeFn::OneArg(encode_filter_properties),
    ),
    MethodDef::method(
        "_decode_filter_properties",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: decode_filter_properties,
        },
    ),
];

/// Creates `_lzma`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    // A missing library fails the import, as a missing dependency of CPython's extension does.
    #[cfg(x2_dlopen_lzma)]
    load_system_library()
        .map_err(|message| vm.rt.raise(objects::Exc::ImportError, message.to_owned()))?;
    let module = crate::module::new(vm, "_lzma")?;
    for definition in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    for (name, value) in [
        ("FORMAT_AUTO", i64::from(FORMAT_AUTO)),
        ("FORMAT_XZ", i64::from(FORMAT_XZ)),
        ("FORMAT_ALONE", i64::from(FORMAT_ALONE)),
        ("FORMAT_RAW", i64::from(FORMAT_RAW)),
        ("CHECK_NONE", i64::from(CHECK_NONE)),
        ("CHECK_CRC32", i64::from(CHECK_CRC32)),
        ("CHECK_CRC64", i64::from(CHECK_CRC64)),
        ("CHECK_SHA256", i64::from(CHECK_SHA256)),
        ("CHECK_ID_MAX", i64::from(CHECK_ID_MAX)),
        ("CHECK_UNKNOWN", i64::from(CHECK_UNKNOWN)),
        ("FILTER_LZMA1", FILTER_LZMA1 as i64),
        ("FILTER_LZMA2", FILTER_LZMA2 as i64),
        ("FILTER_DELTA", FILTER_DELTA as i64),
        ("FILTER_X86", FILTER_X86 as i64),
        ("FILTER_IA64", FILTER_IA64 as i64),
        ("FILTER_ARM", FILTER_ARM as i64),
        ("FILTER_ARMTHUMB", FILTER_ARMTHUMB as i64),
        ("FILTER_SPARC", FILTER_SPARC as i64),
        ("FILTER_POWERPC", FILTER_POWERPC as i64),
        ("MF_HC3", 0x03),
        ("MF_HC4", 0x04),
        ("MF_BT2", 0x12),
        ("MF_BT3", 0x13),
        ("MF_BT4", 0x14),
        ("MODE_FAST", 1),
        ("MODE_NORMAL", 2),
        ("PRESET_DEFAULT", i64::from(PRESET_DEFAULT)),
        ("PRESET_EXTREME", i64::from(PRESET_EXTREME)),
    ] {
        let value = int::from_i64(&mut vm.rt, value)?;
        crate::module::add(vm, module, name, value)?;
    }
    if vm.registered_type(&ERROR_TYPE).is_none() {
        let base = vm.rt.ty(BuiltinType::Exception).value(&vm.rt);
        let class = super::binascii::new_exception(vm, "_lzma", "LZMAError", base)?;
        let doc = string::from_str(&mut vm.rt, "Call to liblzma failed.")?;
        let key = intern::intern_static(&mut vm.rt, "__doc__")?;
        let class_value = class.value(&vm.rt);
        attribute::setattr(&mut vm.rt, class_value, key, doc)?;
        vm.register_type(&ERROR_TYPE, class);
    }
    let error = vm
        .registered_type(&ERROR_TYPE)
        .expect("registered above")
        .value(&vm.rt);
    crate::module::add(vm, module, "LZMAError", error)?;
    let compressor = bz2::new_type(
        vm,
        &COMPRESSOR_TYPE,
        "_lzma",
        "LZMACompressor",
        COMPRESSOR_DOC,
        COMPRESSOR_METHODS,
    )?;
    crate::module::add(vm, module, "LZMACompressor", compressor)?;
    let decompressor = bz2::new_type(
        vm,
        &DECOMPRESSOR_TYPE,
        "_lzma",
        "LZMADecompressor",
        DECOMPRESSOR_DOC,
        DECOMPRESSOR_METHODS,
    )?;
    crate::module::add(vm, module, "LZMADecompressor", decompressor)?;
    Ok(module)
}
