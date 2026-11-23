//! `ZstdDecompressor` (CPython's `Modules/_zstd/decompressor.c`).

use core::cell::RefCell;
use core::ffi::c_void;
use core::mem;
use std::rc::Rc;

use abi::Value;
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, buffer, bytes, native};

use super::super::compression::{Output, max_length};
use super::super::clinic::{self, Signature};
use super::super::release::{self, Detached, HeldBytes, NativeMutex};
use super::dict::DictData;
use super::{
    DictType, Failure, Operation, commit, docs, ffi, for_each_option, out_buffer, parameter_error,
    parse_zstd_dict, raise_error, raise_failure, zstd_error,
};

struct DecompressorState {
    dctx: *mut ffi::DCtx,
    /// The dictionary the context references, kept alive until the context is freed.
    dict: Option<Rc<DictData>>,
    /// Input that was not consumed yet (CPython's `input_buffer[in_begin:in_end]`); after the
    /// end of the frame, the data that followed it.
    pending: Vec<u8>,
    needs_input: bool,
    /// The end of the first frame was reached.
    eof: bool,
}

impl Drop for DecompressorState {
    fn drop(&mut self) {
        // SAFETY: created by `ZSTD_createDCtx` and freed once; the dictionary is released
        // after this, when the fields drop.
        unsafe { ffi::ZSTD_freeDCtx(self.dctx) };
    }
}

impl DecompressorState {
    /// CPython's `_zstd_load_d_dict`: digested unless the argument says otherwise.
    fn load_dict(&mut self, rt: &mut Rt, zstd_dict: Value) -> PyResult<()> {
        let (data, kind) = parse_zstd_dict(rt, zstd_dict, DictType::Digested)?;
        let content = data.content.as_ptr().cast::<c_void>();
        let length = data.content.len();
        let code = match kind {
            DictType::Digested => {
                let Some(ddict) = data.ddict(rt) else {
                    return Err(raise_error(
                        rt,
                        "Failed to create a ZSTD_DDict instance from Zstandard dictionary content.",
                    ));
                };
                // SAFETY: the digested dictionary lives as long as `data`, which this
                // decompressor keeps until its context is freed.
                unsafe { ffi::ZSTD_DCtx_refDDict(self.dctx, ddict) }
            }
            // SAFETY: libzstd copies the dictionary.
            DictType::Undigested => unsafe {
                ffi::ZSTD_DCtx_loadDictionary(self.dctx, content, length)
            },
            // SAFETY: the prefix stays in `data`, which outlives the context.
            DictType::Prefix => unsafe { ffi::ZSTD_DCtx_refPrefix(self.dctx, content, length) },
        };
        if ffi::is_error(code) {
            return Err(zstd_error(rt, Operation::LoadDDict, code));
        }
        self.dict = Some(data);
        Ok(())
    }

    /// CPython's `decompress_lock_held`: `ZSTD_decompressStream` until the frame ends, the
    /// input is consumed or the output reaches `max`; returns the output and the input
    /// consumed.
    fn decompress(
        &mut self,
        input: &[u8],
        max: Option<usize>,
    ) -> Result<(Vec<u8>, usize), Failure> {
        let mut source = ffi::InBuffer {
            src: input.as_ptr().cast(),
            size: input.len(),
            pos: 0,
        };
        let mut output = Output::new(max);
        loop {
            let mut out = out_buffer(&mut output);
            // SAFETY: the input is live and the output window is reserved and unwritten.
            let code =
                unsafe { ffi::ZSTD_decompressStream(self.dctx, &raw mut out, &raw mut source) };
            commit(&mut output, &out);
            if ffi::is_error(code) {
                return Err(Failure::Zstd(Operation::Decompress, code));
            }
            if code == 0 {
                self.eof = true;
                break;
            }
            if output.full() {
                if output.at_limit() {
                    break;
                }
                output.grow();
            } else if source.pos == source.size {
                break;
            }
        }
        Ok((output.finish(), source.pos))
    }

    /// CPython's `decompressor_reset_session_lock_held`, after a failure.
    fn reset_session(&mut self) {
        self.pending = Vec::new();
        self.needs_input = true;
        self.eof = false;
        // SAFETY: the context is live; resetting the session never fails.
        unsafe { ffi::ZSTD_DCtx_reset(self.dctx, ffi::RESET_SESSION_ONLY) };
    }

    /// CPython's `stream_decompress_lock_held`, past the `eof` check: prepends the pending
    /// input and keeps what is left unconsumed.
    fn stream_decompress(&mut self, data: &[u8], max: Option<usize>) -> Result<Vec<u8>, Failure> {
        let mut buffered = mem::take(&mut self.pending);
        let input: &[u8] = if buffered.is_empty() {
            data
        } else {
            buffered.extend_from_slice(data);
            &buffered
        };
        let (output, consumed) = match self.decompress(input, max) {
            Ok(result) => result,
            Err(failure) => {
                self.reset_session();
                return Err(failure);
            }
        };
        let rest = &input[consumed.min(input.len())..];
        if rest.is_empty() {
            self.needs_input = !(max == Some(output.len()) || self.eof);
        } else {
            self.needs_input = false;
            self.pending = rest.to_vec();
        }
        Ok(output)
    }
}

struct Decompressor {
    /// Held by every method that uses the context (CPython's per-object `lock`), which runs
    /// libzstd with the GIL released.
    lock: NativeMutex,
    state: RefCell<DecompressorState>,
}

// SAFETY: the payload owns only libzstd state and Rust buffers; no GC references.
unsafe impl native::NativeObject for Decompressor {
    /// Pending input plus the context's memory (its window grows with the frame).
    fn external_bytes(&self) -> usize {
        self.state.try_borrow().map_or(0, |state| {
            // SAFETY: a pure query of a live context; callers hold the object's lock or are
            // the only user (allocation).
            state.pending.capacity() + unsafe { ffi::ZSTD_sizeof_DCtx(state.dctx) }
        })
    }
}

fn decompressor(value: &Value) -> &Decompressor {
    native::get::<Decompressor>(value).expect("method descriptor validates the receiver")
}

static NEW: Signature = Signature {
    name: "ZstdDecompressor",
    qualified: "ZstdDecompressor",
    params: &["zstd_dict", "options"],
    positional_only: 0,
    positional: 2,
    required: 0,
};

/// `ZstdDecompressor(zstd_dict=None, options=None)`.
fn decompressor_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [zstd_dict, options] = clinic::bind(rt, &NEW, args, names)?;
    let given = |value: Value| !value.is_missing() && !value.is_none();
    // SAFETY: creates a context with the default allocator.
    let dctx = unsafe { ffi::ZSTD_createDCtx() };
    if dctx.is_null() {
        return Err(raise_error(rt, "Unable to create ZSTD_DCtx instance."));
    }
    let mut state = DecompressorState {
        dctx,
        dict: None,
        pending: Vec::new(),
        needs_input: true,
        eof: false,
    };
    if given(zstd_dict) {
        state.load_dict(rt, zstd_dict)?;
    }
    if given(options) {
        let dctx = state.dctx;
        for_each_option(rt, options, false, |rt, key, value| {
            // SAFETY: the context is live.
            let code = unsafe { ffi::ZSTD_DCtx_setParameter(dctx, key, value) };
            if ffi::is_error(code) {
                return Err(parameter_error(rt, false, key, value));
            }
            Ok(())
        })?;
    }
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

static DECOMPRESS: Signature = Signature {
    name: "decompress",
    qualified: "ZstdDecompressor.decompress",
    params: &["data", "max_length"],
    positional_only: 0,
    positional: 2,
    required: 1,
};

/// Why a `decompress()` call produced no output.
enum Refusal {
    Eof,
    Failed(Failure),
}

/// `ZstdDecompressor.decompress(data, max_length=-1)`.
fn decompress_method(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, max] = clinic::bind(rt, &DECOMPRESS, args, names)?;
    if !buffer::supports(rt, data)? {
        buffer::with_bytes(rt, data, |_| ())?;
    }
    let max = max_length(rt, max)?;
    let held = HeldBytes::new(rt, data)?;
    let object = decompressor(&this);
    let guard = object.lock.lock(rt);
    let result = {
        let mut borrowed = object.state.borrow_mut();
        if borrowed.eof {
            Err(Refusal::Eof)
        } else {
            // SAFETY: the object's lock is held until the closure returns, so no other
            // thread uses the context; the closure leaves the dictionary's reference count
            // alone.
            let decoder = unsafe { Detached::new(&mut *borrowed) };
            let input = held.as_slice();
            release::released(rt, move || {
                decoder.into_inner().stream_decompress(input, max)
            })
            .map_err(Refusal::Failed)
        }
    };
    native::sync_external::<Decompressor>(rt, &this);
    drop(guard);
    held.release(rt);
    match result {
        Ok(output) => bytes::from_bytes(rt, &output),
        Err(Refusal::Eof) => {
            Err(rt.raise(Exc::EOFError, "Already at the end of a Zstandard frame."))
        }
        Err(Refusal::Failed(failure)) => Err(raise_failure(rt, failure)),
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

/// `unused_data`: the data after the frame once it ended, `b''` before.
fn unused_data(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = decompressor(&this);
    let data = {
        let _guard = object.lock.lock(rt);
        let state = object.state.borrow();
        if state.eof {
            state.pending.clone()
        } else {
            Vec::new()
        }
    };
    bytes::from_bytes(rt, &data)
}

/// The namespace of `ZstdDecompressor`.
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(decompressor_new)),
    MethodDef::method("decompress", NativeFn::Keywords(decompress_method))
        .with_doc(docs::DECOMPRESS),
    MethodDef::getter("eof", eof)
        .as_member()
        .with_doc(docs::EOF),
    MethodDef::getter("needs_input", needs_input)
        .as_member()
        .with_doc(docs::NEEDS_INPUT),
    MethodDef::getter("unused_data", unused_data).with_doc(docs::UNUSED_DATA),
];
