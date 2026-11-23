//! `ZstdCompressor` (CPython's `Modules/_zstd/compressor.c`).

use core::cell::RefCell;
use core::ffi::{c_int, c_ulonglong, c_void};
use core::ptr;
use std::rc::Rc;

use abi::Value;
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, buffer, bytes, int, native};

use super::super::compression::Output;
use super::super::clinic::{self, Signature};
use super::super::release::{self, Detached, HeldBytes, NativeMutex};
use super::dict::DictData;
use super::{
    DictType, Failure, Operation, commit, docs, ffi, for_each_option, is_int, out_buffer,
    parameter_error, parse_zstd_dict, raise_error, raise_failure, zstd_error,
};

struct CompressorState {
    cctx: *mut ffi::CCtx,
    /// The dictionary the context references, kept alive until the context is freed.
    dict: Option<Rc<DictData>>,
    /// The directive of the last successful call; `ZSTD_e_end` initially.
    last_mode: c_int,
    /// `nb_workers` was set: libzstd compresses on worker threads.
    use_multithread: bool,
    /// Worker threads may still be compressing submitted data.
    mt_maybe_busy: bool,
    compression_level: c_int,
}

impl Drop for CompressorState {
    fn drop(&mut self) {
        if self.mt_maybe_busy {
            // `ZSTD_freeCCtx` frees the context's copy of a loaded dictionary before it stops
            // the workers; starting a frame without input makes libzstd wait for them.
            let mut input = ffi::InBuffer {
                src: ptr::null(),
                size: 0,
                pos: 0,
            };
            let mut output = ffi::OutBuffer {
                dst: ptr::null_mut(),
                size: 0,
                pos: 0,
            };
            // SAFETY: the context is live; empty buffers are valid.
            unsafe {
                ffi::ZSTD_CCtx_reset(self.cctx, ffi::RESET_SESSION_ONLY);
                ffi::ZSTD_compressStream2(
                    self.cctx,
                    &raw mut output,
                    &raw mut input,
                    ffi::E_CONTINUE,
                );
            }
        }
        // SAFETY: created by `ZSTD_createCCtx` and freed once; the dictionary is released
        // after this, when the fields drop.
        unsafe { ffi::ZSTD_freeCCtx(self.cctx) };
    }
}

impl CompressorState {
    /// CPython's `_zstd_set_c_level`.
    fn set_level(&mut self, rt: &mut Rt, level: c_int) -> PyResult<()> {
        // SAFETY: pure queries of the library.
        let (min, max) = unsafe { (ffi::ZSTD_minCLevel(), ffi::ZSTD_maxCLevel()) };
        if level < min || level > max {
            return Err(rt.raise(
                Exc::ValueError,
                format!("illegal compression level {level}; the valid range is [{min}, {max}]"),
            ));
        }
        self.compression_level = level;
        // SAFETY: the context is live.
        let code =
            unsafe { ffi::ZSTD_CCtx_setParameter(self.cctx, ffi::C_COMPRESSION_LEVEL, level) };
        if ffi::is_error(code) {
            return Err(zstd_error(rt, Operation::SetCLevel, code));
        }
        Ok(())
    }

    /// CPython's `_zstd_set_c_parameters`.
    fn set_parameters(&mut self, rt: &mut Rt, options: Value) -> PyResult<()> {
        for_each_option(rt, options, true, |rt, key, value| {
            if key == ffi::C_COMPRESSION_LEVEL {
                return self.set_level(rt, value);
            }
            if key == ffi::C_NB_WORKERS && value != 0 {
                self.use_multithread = true;
            }
            // SAFETY: the context is live.
            let code = unsafe { ffi::ZSTD_CCtx_setParameter(self.cctx, key, value) };
            if ffi::is_error(code) {
                return Err(parameter_error(rt, true, key, value));
            }
            Ok(())
        })
    }

    /// CPython's `_zstd_load_c_dict`: undigested unless the argument says otherwise.
    fn load_dict(&mut self, rt: &mut Rt, zstd_dict: Value) -> PyResult<()> {
        let (data, kind) = parse_zstd_dict(rt, zstd_dict, DictType::Undigested)?;
        let content = data.content.as_ptr().cast::<c_void>();
        let length = data.content.len();
        let code = match kind {
            DictType::Digested => {
                let Some(cdict) = data.cdict(rt, self.compression_level) else {
                    return Err(raise_error(
                        rt,
                        "Failed to create a ZSTD_CDict instance from Zstandard dictionary content.",
                    ));
                };
                // SAFETY: the digested dictionary lives as long as `data`, which this
                // compressor keeps until its context is freed.
                unsafe { ffi::ZSTD_CCtx_refCDict(self.cctx, cdict) }
            }
            // SAFETY: libzstd copies the dictionary.
            DictType::Undigested => unsafe {
                ffi::ZSTD_CCtx_loadDictionary(self.cctx, content, length)
            },
            // SAFETY: the prefix stays in `data`, which outlives the context.
            DictType::Prefix => unsafe { ffi::ZSTD_CCtx_refPrefix(self.cctx, content, length) },
        };
        if ffi::is_error(code) {
            return Err(zstd_error(rt, Operation::LoadCDict, code));
        }
        self.dict = Some(data);
        Ok(())
    }

    /// CPython's `compress_lock_held`: one `ZSTD_compressStream2` pass over `data` with
    /// `directive`, the output starting at `ZSTD_compressBound(len(data))`.
    fn compress(&mut self, data: &[u8], directive: c_int) -> Result<Vec<u8>, Failure> {
        let mut input = ffi::InBuffer {
            src: data.as_ptr().cast(),
            size: data.len(),
            pos: 0,
        };
        // SAFETY: a pure function of the size.
        let bound = unsafe { ffi::ZSTD_compressBound(data.len()) };
        if bound > isize::MAX as usize {
            return Err(Failure::NoMemory);
        }
        let Some(mut output) = Output::with_size(bound) else {
            return Err(Failure::NoMemory);
        };
        loop {
            let mut out = out_buffer(&mut output);
            // SAFETY: the input is live and the output window is reserved and unwritten.
            let code = unsafe {
                ffi::ZSTD_compressStream2(self.cctx, &raw mut out, &raw mut input, directive)
            };
            commit(&mut output, &out);
            if ffi::is_error(code) {
                return Err(Failure::Zstd(Operation::Compress, code));
            }
            if code == 0 {
                break;
            }
            if output.full() {
                output.grow();
            }
        }
        Ok(output.finish())
    }

    /// CPython's `compress_mt_continue_lock_held`: `ZSTD_e_continue` with worker threads,
    /// collecting what they have finished.
    fn compress_mt_continue(&mut self, data: &[u8]) -> Result<Vec<u8>, Failure> {
        let mut input = ffi::InBuffer {
            src: data.as_ptr().cast(),
            size: data.len(),
            pos: 0,
        };
        let mut output = Output::new(None);
        loop {
            let mut out = out_buffer(&mut output);
            let mut code;
            loop {
                // SAFETY: as in `compress`.
                code = unsafe {
                    ffi::ZSTD_compressStream2(
                        self.cctx,
                        &raw mut out,
                        &raw mut input,
                        ffi::E_CONTINUE,
                    )
                };
                if out.pos == out.size || input.pos == input.size || ffi::is_error(code) {
                    break;
                }
            }
            commit(&mut output, &out);
            if ffi::is_error(code) {
                return Err(Failure::Zstd(Operation::Compress, code));
            }
            if output.full() {
                output.grow();
            } else if input.pos == input.size {
                break;
            }
        }
        Ok(output.finish())
    }

    /// The bookkeeping after `compress()` or `flush()` with `mode` (CPython's tail of both).
    fn finish_call(
        &mut self,
        mode: c_int,
        result: Result<Vec<u8>, Failure>,
    ) -> Result<Vec<u8>, Failure> {
        if result.is_ok() {
            self.last_mode = mode;
        } else {
            self.last_mode = ffi::E_END;
            // SAFETY: the context is live; resetting the session never fails.
            unsafe { ffi::ZSTD_CCtx_reset(self.cctx, ffi::RESET_SESSION_ONLY) };
        }
        self.mt_maybe_busy = self.use_multithread && (result.is_err() || mode != ffi::E_END);
        result
    }
}

struct Compressor {
    /// Held by every method that uses the context (CPython's per-object `lock`), which runs
    /// libzstd with the GIL released.
    lock: NativeMutex,
    state: RefCell<CompressorState>,
}

// SAFETY: the payload owns only libzstd state and Rust data; no GC references.
unsafe impl native::NativeObject for Compressor {
    /// The context's memory (its workspace grows on the first compression), so a program
    /// dropping many compressors makes the collector run as CPython frees them at once.
    fn external_bytes(&self) -> usize {
        self.state.try_borrow().map_or(0, |state| {
            // SAFETY: a pure query of a live context; callers hold the object's lock or are
            // the only user (allocation).
            unsafe { ffi::ZSTD_sizeof_CCtx(state.cctx) }
        })
    }
}

fn compressor(value: &Value) -> &Compressor {
    native::get::<Compressor>(value).expect("method descriptor validates the receiver")
}

static NEW: Signature = Signature {
    name: "ZstdCompressor",
    qualified: "ZstdCompressor",
    params: &["level", "options", "zstd_dict"],
    positional_only: 0,
    positional: 3,
    required: 0,
};

/// `ZstdCompressor(level=None, options=None, zstd_dict=None)`.
fn compressor_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [level, options, zstd_dict] = clinic::bind(rt, &NEW, args, names)?;
    let given = |value: Value| !value.is_missing() && !value.is_none();
    // SAFETY: creates a context with the default allocator.
    let cctx = unsafe { ffi::ZSTD_createCCtx() };
    if cctx.is_null() {
        return Err(raise_error(rt, "Unable to create ZSTD_CCtx instance."));
    }
    let mut state = CompressorState {
        cctx,
        dict: None,
        last_mode: ffi::E_END,
        use_multithread: false,
        mt_maybe_busy: false,
        compression_level: ffi::CLEVEL_DEFAULT,
    };
    if given(level) && given(options) {
        return Err(rt.raise(
            Exc::TypeError,
            "Only one of level or options should be used.",
        ));
    }
    if given(level) {
        if !is_int(rt, level) {
            return Err(rt.raise(Exc::TypeError, "invalid type for level, expected int"));
        }
        let Some(level) = int::small(level).and_then(|level| c_int::try_from(level).ok()) else {
            // SAFETY: pure queries of the library.
            let (min, max) = unsafe { (ffi::ZSTD_minCLevel(), ffi::ZSTD_maxCLevel()) };
            return Err(rt.raise(
                Exc::ValueError,
                format!("illegal compression level; the valid range is [{min}, {max}]"),
            ));
        };
        state.set_level(rt, level)?;
    }
    if given(options) {
        state.set_parameters(rt, options)?;
    }
    if given(zstd_dict) {
        state.load_dict(rt, zstd_dict)?;
    }
    let ty = Gc::<Type>::downcast(class).expect("constructor receives its class");
    native::alloc(
        rt,
        ty,
        Compressor {
            lock: NativeMutex::new(),
            state: RefCell::new(state),
        },
    )
}

fn finish(rt: &mut Rt, result: Result<Vec<u8>, Failure>) -> PyResult<Value> {
    match result {
        Ok(output) => bytes::from_bytes(rt, &output),
        Err(failure) => Err(raise_failure(rt, failure)),
    }
}

static COMPRESS: Signature = Signature {
    name: "compress",
    qualified: "ZstdCompressor.compress",
    params: &["data", "mode"],
    positional_only: 0,
    positional: 2,
    required: 1,
};

/// `ZstdCompressor.compress(data, mode=ZstdCompressor.CONTINUE)`.
fn compress_method(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, mode] = clinic::bind(rt, &COMPRESS, args, names)?;
    if !buffer::supports(rt, data)? {
        buffer::with_bytes(rt, data, |_| ())?;
    }
    let mode = clinic::c_int(rt, mode, ffi::E_CONTINUE)?;
    if !matches!(mode, ffi::E_CONTINUE | ffi::E_FLUSH | ffi::E_END) {
        return Err(rt.raise(
            Exc::ValueError,
            "mode argument wrong value, it should be one of ZstdCompressor.CONTINUE, ZstdCompressor.FLUSH_BLOCK, ZstdCompressor.FLUSH_FRAME.",
        ));
    }
    let held = HeldBytes::new(rt, data)?;
    let object = compressor(&this);
    let guard = object.lock.lock(rt);
    let result = {
        let mut borrowed = object.state.borrow_mut();
        // SAFETY: the object's lock is held until the closure returns, so no other thread
        // uses the context; the closure leaves the dictionary's reference count alone.
        let state = unsafe { Detached::new(&mut *borrowed) };
        let input = held.as_slice();
        release::released(rt, move || {
            let state = state.into_inner();
            let result = if state.use_multithread && mode == ffi::E_CONTINUE {
                state.compress_mt_continue(input)
            } else {
                state.compress(input, mode)
            };
            state.finish_call(mode, result)
        })
    };
    native::sync_external::<Compressor>(rt, &this);
    drop(guard);
    held.release(rt);
    finish(rt, result)
}

static FLUSH: Signature = Signature {
    name: "flush",
    qualified: "ZstdCompressor.flush",
    params: &["mode"],
    positional_only: 0,
    positional: 1,
    required: 0,
};

/// `ZstdCompressor.flush(mode=ZstdCompressor.FLUSH_FRAME)`.
fn flush_method(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [mode] = clinic::bind(rt, &FLUSH, args, names)?;
    let mode = clinic::c_int(rt, mode, ffi::E_END)?;
    if mode != ffi::E_END && mode != ffi::E_FLUSH {
        return Err(rt.raise(
            Exc::ValueError,
            "mode argument wrong value, it should be ZstdCompressor.FLUSH_FRAME or ZstdCompressor.FLUSH_BLOCK.",
        ));
    }
    let object = compressor(&this);
    let guard = object.lock.lock(rt);
    let result = {
        let mut borrowed = object.state.borrow_mut();
        // SAFETY: as in `compress_method`.
        let state = unsafe { Detached::new(&mut *borrowed) };
        release::released(rt, move || {
            let state = state.into_inner();
            let result = state.compress(&[], mode);
            state.finish_call(mode, result)
        })
    };
    native::sync_external::<Compressor>(rt, &this);
    drop(guard);
    finish(rt, result)
}

static SET_PLEDGED_INPUT_SIZE: Signature = Signature {
    name: "set_pledged_input_size",
    qualified: "ZstdCompressor.set_pledged_input_size",
    params: &["size"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

/// `ZstdCompressor.set_pledged_input_size(size, /)`.
fn set_pledged_input_size(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [size] = clinic::bind(rt, &SET_PLEDGED_INPUT_SIZE, args, names)?;
    let size = if size.is_none() {
        ffi::CONTENTSIZE_UNKNOWN
    } else {
        if !is_int(rt, size) {
            return Err(rt.raise(Exc::TypeError, "an integer is required"));
        }
        let pledged = int::small(size)
            .and_then(|size| c_ulonglong::try_from(size).ok())
            .filter(|&size| size < ffi::CONTENTSIZE_ERROR);
        let Some(pledged) = pledged else {
            return Err(rt.raise(
                Exc::ValueError,
                format!(
                    "size argument should be a positive int less than {}",
                    ffi::CONTENTSIZE_ERROR
                ),
            ));
        };
        pledged
    };
    let object = compressor(&this);
    let code = {
        let _guard = object.lock.lock(rt);
        let state = object.state.borrow();
        if state.last_mode == ffi::E_END {
            // SAFETY: the context is live.
            Some(unsafe { ffi::ZSTD_CCtx_setPledgedSrcSize(state.cctx, size) })
        } else {
            None
        }
    };
    match code {
        None => Err(rt.raise(
            Exc::ValueError,
            "set_pledged_input_size() method must be called when last_mode == FLUSH_FRAME",
        )),
        Some(code) if ffi::is_error(code) => {
            Err(zstd_error(rt, Operation::SetPledgedInputSize, code))
        }
        Some(_) => Ok(Value::NONE),
    }
}

fn last_mode(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = compressor(&this);
    let mode = {
        let _guard = object.lock.lock(rt);
        object.state.borrow().last_mode
    };
    Ok(Value::int(i64::from(mode)).expect("small constant"))
}

/// The namespace of `ZstdCompressor` (the end directives are added at creation).
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(compressor_new)),
    MethodDef::method("compress", NativeFn::Keywords(compress_method)).with_doc(docs::COMPRESS),
    MethodDef::method("flush", NativeFn::Keywords(flush_method)).with_doc(docs::FLUSH),
    MethodDef::method(
        "set_pledged_input_size",
        NativeFn::Keywords(set_pledged_input_size),
    )
    .with_doc(docs::SET_PLEDGED_INPUT_SIZE),
    MethodDef::getter("last_mode", last_mode)
        .as_member()
        .with_doc(docs::LAST_MODE),
];
