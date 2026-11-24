//! `internal:brotli`: streaming Brotli over the system libbrotlienc/libbrotlidec (ADR 0189),
//! the codec behind `CompressionStream("brotli")`/`DecompressionStream("brotli")` and, with the
//! same functions, `node:zlib`'s `BrotliCompress`/`BrotliDecompress`.
//!
//! | Function | Result |
//! |---|---|
//! | `createEncoder()` / `createDecoder()` | a handle owning a libbrotli instance (destroyed with it) |
//! | `setEncoderParameter(enc, param, value)` / `setDecoderParameter(dec, param, value)` | whether libbrotli accepted the `BROTLI_PARAM_*` / `BROTLI_DECODER_PARAM_*` value |
//! | `encode(enc, src, op)` | a `Uint8Array` of everything `BrotliEncoderCompressStream` produced for `src` with `op` (0 process, 1 flush, 2 finish, 3 emit metadata) |
//! | `decode(dec, src)` | a `Uint8Array` of everything `BrotliDecoderDecompressStream` produced for `src`; the outcome is kept in the handle |
//! | `decoderStatus(dec)` | 0 needs more input, 1 done, 2 done with input left over, 3 failed |
//! | `decoderError(dec)` | the failure's libbrotli name (`_ERROR_FORMAT_…`), or `""` |
//! | `encoderVersion()` / `decoderVersion()` | the library's `BrotliEncoderVersion()` / `BrotliDecoderVersion()` |
//!
//! Sources are any `ArrayBuffer`, typed array, `DataView` or C-contiguous Python buffer,
//! lent without a copy for the call. No call runs guest code. Without a usable libbrotli at
//! build time (`cfg(x2_brotli)` unset) every function raises a `RuntimeError`.

#![cfg_attr(not(x2_brotli), allow(dead_code, reason = "the codec paths need libbrotli"))]

use core::cell::Cell;

use abi::Value;
use objects::dict::{self, Dict};
use objects::{
    BuiltinType, Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet,
    TypeFlags, native, to_abi, typeops,
};

use super::buffers::{uint8_from_vec, with_source};
#[cfg(x2_brotli)]
use super::type_rt;
use super::{add_natives, arg, int_value, new_str, type_error};
use crate::VmThread;
use crate::registry::{StateKey, TypeKey};

static MODULE: StateKey = StateKey::new("js.library.brotli");
static ENCODER_TYPE: TypeKey = TypeKey::new("js.BrotliEncoder");
static DECODER_TYPE: TypeKey = TypeKey::new("js.BrotliDecoder");

/// Decoder outcomes reported by `decoderStatus`.
const NEEDS_MORE_INPUT: i32 = 0;
const DONE: i32 = 1;
const TRAILING: i32 = 2;
const FAILED: i32 = 3;

/// Output is collected in steps of this many bytes.
const STEP: usize = 64 * 1024;

#[cfg(x2_brotli)]
mod ffi {
    //! The libbrotli entry points used here (`brotli/encode.h`, `brotli/decode.h`).

    use core::ffi::{c_char, c_int, c_void};

    /// `BrotliEncoderState`, opaque.
    #[repr(C)]
    pub struct EncoderState {
        _private: [u8; 0],
    }

    /// `BrotliDecoderState`, opaque.
    #[repr(C)]
    pub struct DecoderState {
        _private: [u8; 0],
    }

    /// `BrotliDecoderResult`.
    pub const RESULT_ERROR: c_int = 0;
    pub const RESULT_SUCCESS: c_int = 1;
    pub const RESULT_NEEDS_MORE_INPUT: c_int = 2;

    unsafe extern "C" {
        pub fn BrotliEncoderCreateInstance(alloc: *const c_void, free: *const c_void, opaque: *mut c_void) -> *mut EncoderState;
        pub fn BrotliEncoderSetParameter(state: *mut EncoderState, param: c_int, value: u32) -> c_int;
        pub fn BrotliEncoderCompressStream(
            state: *mut EncoderState,
            op: c_int,
            available_in: *mut usize,
            next_in: *mut *const u8,
            available_out: *mut usize,
            next_out: *mut *mut u8,
            total_out: *mut usize,
        ) -> c_int;
        pub fn BrotliEncoderDestroyInstance(state: *mut EncoderState);
        pub fn BrotliEncoderVersion() -> u32;
        pub fn BrotliDecoderCreateInstance(alloc: *const c_void, free: *const c_void, opaque: *mut c_void) -> *mut DecoderState;
        pub fn BrotliDecoderSetParameter(state: *mut DecoderState, param: c_int, value: u32) -> c_int;
        pub fn BrotliDecoderDecompressStream(
            state: *mut DecoderState,
            available_in: *mut usize,
            next_in: *mut *const u8,
            available_out: *mut usize,
            next_out: *mut *mut u8,
            total_out: *mut usize,
        ) -> c_int;
        pub fn BrotliDecoderHasMoreOutput(state: *const DecoderState) -> c_int;
        pub fn BrotliDecoderGetErrorCode(state: *const DecoderState) -> c_int;
        pub fn BrotliDecoderErrorString(code: c_int) -> *const c_char;
        pub fn BrotliDecoderDestroyInstance(state: *mut DecoderState);
        pub fn BrotliDecoderVersion() -> u32;
    }
}

/// An encoder handle: the libbrotli instance, destroyed with the handle.
struct Encoder {
    #[cfg(x2_brotli)]
    state: *mut ffi::EncoderState,
}

/// A decoder handle: the libbrotli instance and the outcome of the last `decode`.
struct Decoder {
    #[cfg(x2_brotli)]
    state: *mut ffi::DecoderState,
    status: Cell<i32>,
    error: Cell<i32>,
}

// SAFETY: the payloads hold no GC references, only libbrotli instances they own.
unsafe impl native::NativeObject for Encoder {}
// SAFETY: as for `Encoder`.
unsafe impl native::NativeObject for Decoder {}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: the instance was created for this handle and is destroyed once, here.
        #[cfg(x2_brotli)]
        unsafe {
            ffi::BrotliEncoderDestroyInstance(self.state);
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: as for `Encoder`.
        #[cfg(x2_brotli)]
        unsafe {
            ffi::BrotliDecoderDestroyInstance(self.state);
        }
    }
}

/// A function of the module.
const fn function(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

/// The typed entry of a module function: the boxed body over boxed arguments, `Value::ERR`
/// with the exception pending on failure. None of the bodies runs guest code.
macro_rules! typed_entry {
    ($entry:ident, $body:ident) => {
        extern "C" fn $entry(th: *mut abi::Thread) -> u64 {
            // SAFETY: compiled code passes the running thread.
            let rt = unsafe { Rt::from_thread(th) };
            to_abi($body(rt, Value::UNDEFINED, &[]))
        }
    };
    ($entry:ident, $body:ident, $a:ident) => {
        extern "C" fn $entry(th: *mut abi::Thread, $a: Value) -> u64 {
            // SAFETY: compiled code passes the running thread.
            let rt = unsafe { Rt::from_thread(th) };
            to_abi($body(rt, Value::UNDEFINED, &[$a]))
        }
    };
    ($entry:ident, $body:ident, $a:ident, $b:ident) => {
        extern "C" fn $entry(th: *mut abi::Thread, $a: Value, $b: Value) -> u64 {
            // SAFETY: compiled code passes the running thread.
            let rt = unsafe { Rt::from_thread(th) };
            to_abi($body(rt, Value::UNDEFINED, &[$a, $b]))
        }
    };
    ($entry:ident, $body:ident, $a:ident, $b:ident, $c:ident) => {
        extern "C" fn $entry(th: *mut abi::Thread, $a: Value, $b: Value, $c: Value) -> u64 {
            // SAFETY: compiled code passes the running thread.
            let rt = unsafe { Rt::from_thread(th) };
            to_abi($body(rt, Value::UNDEFINED, &[$a, $b, $c]))
        }
    };
}

typed_entry!(create_encoder_typed, create_encoder);
typed_entry!(create_decoder_typed, create_decoder);
typed_entry!(set_encoder_parameter_typed, set_encoder_parameter, handle, param, value);
typed_entry!(set_decoder_parameter_typed, set_decoder_parameter, handle, param, value);
typed_entry!(encode_typed, encode, handle, source, op);
typed_entry!(decode_typed, decode, handle, source);
typed_entry!(decoder_status_typed, decoder_status, handle);
typed_entry!(decoder_error_typed, decoder_error, handle);
typed_entry!(encoder_version_typed, encoder_version);
typed_entry!(decoder_version_typed, decoder_version);

const fn sig(entry: *const (), args: &'static [SigArg], effects: SigEffects) -> NativeSig {
    NativeSig { entry, thread: true, args, ret: SigRet::Value, effects }
}

const ALLOCATES: SigEffects = SigEffects::ALLOCATES.union(SigEffects::THROWS);
const STEPS: SigEffects = SigEffects::ALLOCATES.union(SigEffects::WRITES).union(SigEffects::THROWS);
const SETS: SigEffects = SigEffects::WRITES.union(SigEffects::THROWS);
const READS: SigEffects = SigEffects::READS.union(SigEffects::THROWS);

static CREATE_ENCODER: NativeSig = sig(create_encoder_typed as *const (), &[], ALLOCATES);
static CREATE_DECODER: NativeSig = sig(create_decoder_typed as *const (), &[], ALLOCATES);
static SET_ENCODER_PARAMETER: NativeSig =
    sig(set_encoder_parameter_typed as *const (), &[SigArg::Value, SigArg::Value, SigArg::Value], SETS);
static SET_DECODER_PARAMETER: NativeSig =
    sig(set_decoder_parameter_typed as *const (), &[SigArg::Value, SigArg::Value, SigArg::Value], SETS);
static ENCODE: NativeSig = sig(encode_typed as *const (), &[SigArg::Value, SigArg::Value, SigArg::Value], STEPS);
static DECODE: NativeSig = sig(decode_typed as *const (), &[SigArg::Value, SigArg::Value], STEPS);
static DECODER_STATUS: NativeSig = sig(decoder_status_typed as *const (), &[SigArg::Value], READS);
static DECODER_ERROR: NativeSig = sig(decoder_error_typed as *const (), &[SigArg::Value], ALLOCATES);
static ENCODER_VERSION: NativeSig = sig(encoder_version_typed as *const (), &[], SigEffects::ALLOCATES);
static DECODER_VERSION: NativeSig = sig(decoder_version_typed as *const (), &[], SigEffects::ALLOCATES);

static FUNCTIONS: &[MethodDef] = &[
    function("createEncoder", create_encoder).with_sig(&CREATE_ENCODER),
    function("createDecoder", create_decoder).with_sig(&CREATE_DECODER),
    function("setEncoderParameter", set_encoder_parameter).with_sig(&SET_ENCODER_PARAMETER),
    function("setDecoderParameter", set_decoder_parameter).with_sig(&SET_DECODER_PARAMETER),
    function("encode", encode).with_sig(&ENCODE),
    function("decode", decode).with_sig(&DECODE),
    function("decoderStatus", decoder_status).with_sig(&DECODER_STATUS),
    function("decoderError", decoder_error).with_sig(&DECODER_ERROR),
    function("encoderVersion", encoder_version).with_sig(&ENCODER_VERSION),
    function("decoderVersion", decoder_version).with_sig(&DECODER_VERSION),
];

/// Returns the `internal:brotli` module, creating its handle types on first use.
///
/// # Errors
/// Allocation failures.
pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    for (key, name) in [(&ENCODER_TYPE, "BrotliEncoder"), (&DECODER_TYPE, "BrotliDecoder")] {
        let base = vm.rt.ty(BuiltinType::Object);
        let ty = super::native_expando::new_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name,
                module: "js",
                doc: None,
                layout: native::layout(0),
                flags: TypeFlags::NONE,
                methods: &[],
            },
            &[base],
        )?;
        vm.register_type(key, ty);
    }
    let module = dict::new(&mut vm.rt)?;
    let storage = Gc::<Dict>::exact(module).expect("fresh dict");
    add_natives(&mut vm.rt, storage, FUNCTIONS)?;
    vm.set_state(&MODULE, module);
    Ok(module)
}

fn encoder_of<'a>(rt: &mut Rt, value: &'a Value) -> PyResult<&'a Encoder> {
    native::get::<Encoder>(value).ok_or_else(|| type_error(rt, "internal:brotli: expected an encoder handle"))
}

fn decoder_of<'a>(rt: &mut Rt, value: &'a Value) -> PyResult<&'a Decoder> {
    native::get::<Decoder>(value).ok_or_else(|| type_error(rt, "internal:brotli: expected a decoder handle"))
}

/// A `u32` argument (a parameter id, value or operation): a number holding an integer in
/// range, converted without running guest code.
fn u32_arg(rt: &mut Rt, value: Value) -> PyResult<u32> {
    let number = if value.is_int() {
        value.as_int() as f64
    } else if value.is_float() {
        value.as_f64()
    } else {
        f64::NAN
    };
    if (0.0..=f64::from(u32::MAX)).contains(&number) && number.fract() == 0.0 {
        Ok(number as u32)
    } else {
        Err(type_error(rt, "internal:brotli: expected an unsigned 32-bit integer"))
    }
}

#[cfg(not(x2_brotli))]
fn unavailable(rt: &mut Rt) -> objects::Raised {
    rt.raise(objects::Exc::RuntimeError, "Brotli is not available: x2 was built without libbrotli")
}

fn create_encoder(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    #[cfg(x2_brotli)]
    {
        // SAFETY: null allocator functions select libbrotli's default allocator.
        let state = unsafe { ffi::BrotliEncoderCreateInstance(core::ptr::null(), core::ptr::null(), core::ptr::null_mut()) };
        if state.is_null() {
            return Err(rt.raise(objects::Exc::MemoryError, "failed to initialize brotli encoder"));
        }
        let ty = type_rt(rt, &ENCODER_TYPE).expect("internal:brotli initialized");
        native::alloc(rt, ty, Encoder { state })
    }
    #[cfg(not(x2_brotli))]
    {
        Err(unavailable(rt))
    }
}

fn create_decoder(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    #[cfg(x2_brotli)]
    {
        // SAFETY: as in `create_encoder`.
        let state = unsafe { ffi::BrotliDecoderCreateInstance(core::ptr::null(), core::ptr::null(), core::ptr::null_mut()) };
        if state.is_null() {
            return Err(rt.raise(objects::Exc::MemoryError, "failed to initialize brotli decoder"));
        }
        let ty = type_rt(rt, &DECODER_TYPE).expect("internal:brotli initialized");
        native::alloc(rt, ty, Decoder { state, status: Cell::new(NEEDS_MORE_INPUT), error: Cell::new(0) })
    }
    #[cfg(not(x2_brotli))]
    {
        Err(unavailable(rt))
    }
}

fn set_encoder_parameter(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let handle = arg(args, 0);
    let param = u32_arg(rt, arg(args, 1))?;
    let value = u32_arg(rt, arg(args, 2))?;
    let encoder = encoder_of(rt, &handle)?;
    #[cfg(x2_brotli)]
    {
        // SAFETY: the handle owns a live encoder; libbrotli validates the parameter.
        let ok = unsafe { ffi::BrotliEncoderSetParameter(encoder.state, param as core::ffi::c_int, value) };
        Ok(Value::from_bool(ok != 0))
    }
    #[cfg(not(x2_brotli))]
    {
        let _ = (encoder, param, value);
        Err(unavailable(rt))
    }
}

fn set_decoder_parameter(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let handle = arg(args, 0);
    let param = u32_arg(rt, arg(args, 1))?;
    let value = u32_arg(rt, arg(args, 2))?;
    let decoder = decoder_of(rt, &handle)?;
    #[cfg(x2_brotli)]
    {
        // SAFETY: as in `set_encoder_parameter`.
        let ok = unsafe { ffi::BrotliDecoderSetParameter(decoder.state, param as core::ffi::c_int, value) };
        Ok(Value::from_bool(ok != 0))
    }
    #[cfg(not(x2_brotli))]
    {
        let _ = (decoder, param, value);
        Err(unavailable(rt))
    }
}

/// `encode(enc, src, op)`: runs `BrotliEncoderCompressStream` until it consumed `src` and
/// left output space unused.
fn encode(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let handle = arg(args, 0);
    let op = u32_arg(rt, arg(args, 2))?;
    if op > 3 {
        return Err(type_error(rt, "internal:brotli: unknown encoder operation"));
    }
    let encoder = encoder_of(rt, &handle)?;
    #[cfg(x2_brotli)]
    let state = encoder.state;
    #[cfg(not(x2_brotli))]
    let _ = encoder;
    let output = with_source(rt, arg(args, 1), |rt, input| {
        #[cfg(x2_brotli)]
        {
            let mut out: Vec<u8> = Vec::new();
            let mut next_in = input.as_ptr();
            let mut available_in = input.len();
            loop {
                out.reserve(STEP);
                let spare = out.spare_capacity_mut();
                let mut next_out = spare.as_mut_ptr().cast::<u8>();
                let mut available_out = spare.len();
                let before = available_out;
                // SAFETY: the input span is lent for the call and the output points at the
                // vector's spare capacity, `available_out` bytes long.
                let ok = unsafe {
                    ffi::BrotliEncoderCompressStream(
                        state,
                        op as core::ffi::c_int,
                        &raw mut available_in,
                        &raw mut next_in,
                        &raw mut available_out,
                        &raw mut next_out,
                        core::ptr::null_mut(),
                    )
                };
                let written = before - available_out;
                // SAFETY: libbrotli initialized the first `written` spare bytes.
                unsafe { out.set_len(out.len() + written) };
                if ok == 0 {
                    return Err(type_error(rt, "brotli encode failed"));
                }
                // Done once the input is consumed and the encoder stopped short of the space
                // it was given (as Bun's coder decides).
                if available_in == 0 && available_out != 0 {
                    return Ok(out);
                }
            }
        }
        #[cfg(not(x2_brotli))]
        {
            let _ = input;
            Err(unavailable(rt))
        }
    })?;
    uint8_from_vec(rt, output)
}

/// `decode(dec, src)`: runs `BrotliDecoderDecompressStream` until it needs more input, ends
/// or fails, recording the outcome in the handle.
fn decode(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let handle = arg(args, 0);
    let decoder = decoder_of(rt, &handle)?;
    let status = &decoder.status;
    let error = &decoder.error;
    #[cfg(x2_brotli)]
    let state = decoder.state;
    let output = with_source(rt, arg(args, 1), |rt, input| {
        #[cfg(x2_brotli)]
        {
            let _ = rt;
            let mut out: Vec<u8> = Vec::new();
            if status.get() != NEEDS_MORE_INPUT {
                if status.get() == DONE && !input.is_empty() {
                    status.set(TRAILING);
                }
                return Ok(out);
            }
            let mut next_in = input.as_ptr();
            let mut available_in = input.len();
            loop {
                out.reserve(STEP);
                let spare = out.spare_capacity_mut();
                let mut next_out = spare.as_mut_ptr().cast::<u8>();
                let mut available_out = spare.len();
                let before = available_out;
                // SAFETY: as in `encode`.
                let result = unsafe {
                    ffi::BrotliDecoderDecompressStream(
                        state,
                        &raw mut available_in,
                        &raw mut next_in,
                        &raw mut available_out,
                        &raw mut next_out,
                        core::ptr::null_mut(),
                    )
                };
                let written = before - available_out;
                // SAFETY: libbrotli initialized the first `written` spare bytes.
                unsafe { out.set_len(out.len() + written) };
                match result {
                    ffi::RESULT_SUCCESS => {
                        status.set(if available_in == 0 { DONE } else { TRAILING });
                        return Ok(out);
                    }
                    ffi::RESULT_NEEDS_MORE_INPUT => {
                        // SAFETY: the handle owns a live decoder.
                        if written > 0 && unsafe { ffi::BrotliDecoderHasMoreOutput(state) } != 0 {
                            continue;
                        }
                        return Ok(out);
                    }
                    ffi::RESULT_ERROR => {
                        // SAFETY: as above.
                        error.set(unsafe { ffi::BrotliDecoderGetErrorCode(state) });
                        status.set(FAILED);
                        return Ok(out);
                    }
                    // Needs more output: collect another step.
                    _ => {}
                }
            }
        }
        #[cfg(not(x2_brotli))]
        {
            let _ = (input, status, error);
            Err(unavailable(rt))
        }
    })?;
    uint8_from_vec(rt, output)
}

fn decoder_status(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let handle = arg(args, 0);
    let decoder = decoder_of(rt, &handle)?;
    Ok(int_value(i64::from(decoder.status.get())))
}

fn decoder_error(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let handle = arg(args, 0);
    let decoder = decoder_of(rt, &handle)?;
    if decoder.status.get() != FAILED {
        return new_str(rt, "");
    }
    #[cfg(x2_brotli)]
    {
        // SAFETY: libbrotli returns a static NUL-terminated name for every error code.
        let name = unsafe { core::ffi::CStr::from_ptr(ffi::BrotliDecoderErrorString(decoder.error.get())) };
        new_str(rt, &name.to_string_lossy())
    }
    #[cfg(not(x2_brotli))]
    {
        Err(unavailable(rt))
    }
}

fn encoder_version(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    #[cfg(x2_brotli)]
    {
        let _ = rt;
        // SAFETY: a pure query.
        Ok(int_value(i64::from(unsafe { ffi::BrotliEncoderVersion() })))
    }
    #[cfg(not(x2_brotli))]
    {
        Err(unavailable(rt))
    }
}

fn decoder_version(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    #[cfg(x2_brotli)]
    {
        let _ = rt;
        // SAFETY: a pure query.
        Ok(int_value(i64::from(unsafe { ffi::BrotliDecoderVersion() })))
    }
    #[cfg(not(x2_brotli))]
    {
        Err(unavailable(rt))
    }
}

