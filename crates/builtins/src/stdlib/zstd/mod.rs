//! `_zstd`: Zstandard compression over libzstd (ADR 0086), the implementation module of
//! `compression.zstd`.
//!
//! A port of CPython 3.15's `Modules/_zstd`: `_zstdmodule.c` (this file), `zstddict.c`,
//! `compressor.c` and `decompressor.c` each become one Rust file, with the same libzstd calls,
//! parameter checks, messages and docstrings.

mod compressor;
mod decompressor;
mod dict;
mod docs;
mod ffi;
pub(super) mod bun;

use core::ffi::{CStr, c_int, c_uint, c_void};

use abi::Value;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Type, TypeFlags,
    attribute, buffer, bytes, dict as pydict, int, intern, native, slots, string, tuple,
};
use vm::{TypeKey, VmThread};

use super::compression::Output;
use super::clinic::{self, Signature};
use super::release;

/// Registry identity of `compression.zstd.ZstdError`.
pub static ERROR_TYPE: TypeKey = TypeKey::new("compression.zstd.ZstdError");
/// Registry identity of `compression.zstd.ZstdDict`.
pub static DICT_TYPE: TypeKey = TypeKey::new("compression.zstd.ZstdDict");
/// Registry identity of `compression.zstd.ZstdCompressor`.
pub static COMPRESSOR_TYPE: TypeKey = TypeKey::new("compression.zstd.ZstdCompressor");
/// Registry identity of `compression.zstd.ZstdDecompressor`.
pub static DECOMPRESSOR_TYPE: TypeKey = TypeKey::new("compression.zstd.ZstdDecompressor");
/// The `CompressionParameter` enum passed to `set_parameter_types`.
pub static C_PARAMETER_TYPE: TypeKey = TypeKey::new("_zstd.CParameter_type");
/// The `DecompressionParameter` enum passed to `set_parameter_types`.
pub static D_PARAMETER_TYPE: TypeKey = TypeKey::new("_zstd.DParameter_type");

/// The `__module__` and name prefix of the module's types.
const PUBLIC_MODULE: &str = "compression.zstd";

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Option<Gc<Type>> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.registered_type(key)
}

/// Raises `ZstdError` with `message`.
fn raise_error(rt: &mut Rt, message: impl Into<ErrArg>) -> Raised {
    let class = registered(rt, &ERROR_TYPE).expect("_zstd initialized");
    rt.raise_class(class, message)
}

/// The libzstd operation that failed (CPython's `error_type`).
#[derive(Clone, Copy)]
enum Operation {
    Decompress,
    Compress,
    SetPledgedInputSize,
    LoadDDict,
    LoadCDict,
    GetCBounds,
    GetDBounds,
    SetCLevel,
    TrainDict,
    FinalizeDict,
}

impl Operation {
    /// The message before libzstd's error name.
    const fn prefix(self) -> &'static str {
        match self {
            Self::Decompress => "Unable to decompress Zstandard data: ",
            Self::Compress => "Unable to compress Zstandard data: ",
            Self::SetPledgedInputSize => "Unable to set pledged uncompressed content size: ",
            Self::LoadDDict => "Unable to load Zstandard dictionary or prefix for decompression: ",
            Self::LoadCDict => "Unable to load Zstandard dictionary or prefix for compression: ",
            Self::GetCBounds => "Unable to get zstd compression parameter bounds: ",
            Self::GetDBounds => "Unable to get zstd decompression parameter bounds: ",
            Self::SetCLevel => "Unable to set zstd compression level: ",
            Self::TrainDict => "Unable to train the Zstandard dictionary: ",
            Self::FinalizeDict => "Unable to finalize the Zstandard dictionary: ",
        }
    }
}

/// CPython's `set_zstd_error`: `ZstdError` for libzstd error `code` during `operation`.
fn zstd_error(rt: &mut Rt, operation: Operation, code: usize) -> Raised {
    let message = format!("{}{}", operation.prefix(), ffi::error_name(code));
    raise_error(rt, message)
}

/// A failure inside a call that holds an input buffer, raised once the buffer is released.
enum Failure {
    /// `ZstdError` for a libzstd error code.
    Zstd(Operation, usize),
    /// An output buffer that cannot be allocated.
    NoMemory,
}

fn raise_failure(rt: &mut Rt, failure: Failure) -> Raised {
    match failure {
        Failure::Zstd(operation, code) => zstd_error(rt, operation, code),
        Failure::NoMemory => rt.raise(Exc::MemoryError, ErrArg::Empty),
    }
}

/// Names of the compression parameters (CPython's `cp_list`).
const COMPRESSION_PARAMETERS: [(c_int, &str); 19] = [
    (ffi::C_COMPRESSION_LEVEL, "compression_level"),
    (ffi::C_WINDOW_LOG, "window_log"),
    (ffi::C_HASH_LOG, "hash_log"),
    (ffi::C_CHAIN_LOG, "chain_log"),
    (ffi::C_SEARCH_LOG, "search_log"),
    (ffi::C_MIN_MATCH, "min_match"),
    (ffi::C_TARGET_LENGTH, "target_length"),
    (ffi::C_STRATEGY, "strategy"),
    (
        ffi::C_ENABLE_LONG_DISTANCE_MATCHING,
        "enable_long_distance_matching",
    ),
    (ffi::C_LDM_HASH_LOG, "ldm_hash_log"),
    (ffi::C_LDM_MIN_MATCH, "ldm_min_match"),
    (ffi::C_LDM_BUCKET_SIZE_LOG, "ldm_bucket_size_log"),
    (ffi::C_LDM_HASH_RATE_LOG, "ldm_hash_rate_log"),
    (ffi::C_CONTENT_SIZE_FLAG, "content_size_flag"),
    (ffi::C_CHECKSUM_FLAG, "checksum_flag"),
    (ffi::C_DICT_ID_FLAG, "dict_id_flag"),
    (ffi::C_NB_WORKERS, "nb_workers"),
    (ffi::C_JOB_SIZE, "job_size"),
    (ffi::C_OVERLAP_LOG, "overlap_log"),
];

/// Names of the decompression parameters (CPython's `dp_list`).
const DECOMPRESSION_PARAMETERS: [(c_int, &str); 1] = [(ffi::D_WINDOW_LOG_MAX, "window_log_max")];

/// The bounds of a compression (`is_compress`) or decompression parameter.
fn parameter_bounds(is_compress: bool, parameter: c_int) -> ffi::Bounds {
    // SAFETY: pure functions of the parameter.
    unsafe {
        if is_compress {
            ffi::ZSTD_cParam_getBounds(parameter)
        } else {
            ffi::ZSTD_dParam_getBounds(parameter)
        }
    }
}

/// CPython's `set_parameter_error`: the `ValueError` for a rejected parameter setting.
fn parameter_error(rt: &mut Rt, is_compress: bool, key: c_int, value: c_int) -> Raised {
    let (list, kind): (&[(c_int, &str)], &str) = if is_compress {
        (&COMPRESSION_PARAMETERS, "compression")
    } else {
        (&DECOMPRESSION_PARAMETERS, "decompression")
    };
    let name = list
        .iter()
        .find(|(parameter, _)| *parameter == key)
        .map_or_else(
            || format!("unknown parameter (key {key})"),
            |(_, name)| (*name).to_owned(),
        );
    let bounds = parameter_bounds(is_compress, key);
    if ffi::is_error(bounds.error) {
        return rt.raise(
            Exc::ValueError,
            format!("invalid {kind} parameter '{name}'"),
        );
    }
    rt.raise(
        Exc::ValueError,
        format!(
            "{kind} parameter '{name}' received an illegal value {value}; the valid range is [{}, {}]",
            bounds.lower_bound, bounds.upper_bound
        ),
    )
}

/// CPython's `PyLong_AsInt`: `__index__`, `OverflowError` outside C `int`.
fn as_int(rt: &mut Rt, value: Value) -> PyResult<c_int> {
    clinic::c_int(rt, value, 0)
}

/// Whether `value` is an `int` (or a subclass instance), `PyLong_Check`.
fn is_int(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool() || rt.has_type_flags(value, TypeFlags::INT_SUBCLASS)
}

/// Applies each `(key, value)` of an options dict (CPython's `_zstd_set_c_parameters` and
/// `_zstd_set_d_parameters` loops): `forbidden` is the enum type of the other direction,
/// `apply` sets one parameter.
fn for_each_option(
    rt: &mut Rt,
    options: Value,
    is_compress: bool,
    mut apply: impl FnMut(&mut Rt, c_int, c_int) -> PyResult<()>,
) -> PyResult<()> {
    let (caller, forbidden_key, forbidden_name, other) = if is_compress {
        (
            "ZstdCompressor",
            &D_PARAMETER_TYPE,
            "compression",
            "DecompressionParameter",
        )
    } else {
        (
            "ZstdDecompressor",
            &C_PARAMETER_TYPE,
            "decompression",
            "CompressionParameter",
        )
    };
    let Some(table) = Gc::<pydict::Dict>::downcast(options) else {
        let ty = rt.type_of(options);
        let shown = typeops::fully_qualified_name(rt, ty)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!("{caller}() argument 'options' must be dict, not {shown}"),
        ));
    };
    let forbidden = registered(rt, forbidden_key);
    let mut cursor = 0;
    while let Some((key, value)) = pydict::next_item(table, &mut cursor) {
        if forbidden.is_some_and(|ty| rt.type_of(key) == ty) {
            return Err(rt.raise(
                Exc::TypeError,
                format!("{forbidden_name} options dictionary key must not be a {other} attribute"),
            ));
        }
        let key = as_int(rt, key)?;
        let value = as_int(rt, value)?;
        apply(rt, key, value)?;
    }
    Ok(())
}

/// How a `ZstdDict` is loaded (CPython's `dictionary_type`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum DictType {
    Digested = 0,
    Undigested = 1,
    Prefix = 2,
}

/// CPython's `_Py_parse_zstd_dict`: a `ZstdDict`, or a `(ZstdDict, type)` pair from its
/// `as_*` attributes; `default` when no type is given.
fn parse_zstd_dict(
    rt: &mut Rt,
    value: Value,
    default: DictType,
) -> PyResult<(std::rc::Rc<dict::DictData>, DictType)> {
    if let Some(zstd_dict) = native::get::<dict::ZstdDict>(&value)
        && is_dict(rt, value)
    {
        return Ok((zstd_dict.data.clone(), default));
    }
    if let Some(pair) = Gc::<tuple::Tuple>::exact(value)
        && tuple::len(pair) == 2
    {
        let first = tuple::item(pair, 0);
        let second = tuple::item(pair, 1);
        if is_dict(rt, first) && is_int(rt, second) {
            let kind = as_int(rt, second)?;
            let kind = match kind {
                0 => Some(DictType::Digested),
                1 => Some(DictType::Undigested),
                2 => Some(DictType::Prefix),
                _ => None,
            };
            if let (Some(kind), Some(zstd_dict)) = (kind, native::get::<dict::ZstdDict>(&first)) {
                return Ok((zstd_dict.data.clone(), kind));
            }
        }
    }
    Err(rt.raise(
        Exc::TypeError,
        "zstd_dict argument should be a ZstdDict object.",
    ))
}

/// Whether `value` is a `ZstdDict`.
fn is_dict(rt: &mut Rt, value: Value) -> bool {
    registered(rt, &DICT_TYPE).is_some_and(|ty| rt.type_of(value) == ty)
}

// ---- module functions ----

/// A bytes argument (`PyBytes_Check`), `_PyArg_BadArgument` otherwise.
fn bytes_argument(rt: &mut Rt, function: &str, position: usize, value: Value) -> PyResult<Vec<u8>> {
    if !rt.has_type_flags(value, TypeFlags::BYTES_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() argument {position} must be bytes, not {}",
                rt.arg_type_name(value)
            ),
        ));
    }
    buffer::to_vec(rt, value)
}

/// A tuple argument (`PyTuple_Check`), `_PyArg_BadArgument` otherwise.
fn tuple_argument(
    rt: &mut Rt,
    function: &str,
    position: usize,
    value: Value,
) -> PyResult<Gc<tuple::Tuple>> {
    Gc::<tuple::Tuple>::downcast(value).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!(
                "{function}() argument {position} must be tuple, not {}",
                rt.arg_type_name(value)
            ),
        )
    })
}

/// CPython's `calculate_samples_stats`: the size of each sample, which must add up to the
/// length of the concatenation.
fn sample_sizes(rt: &mut Rt, total: usize, sizes: Gc<tuple::Tuple>) -> PyResult<Vec<usize>> {
    const MISMATCH: &str = "The samples size tuple doesn't match the concatenation's size.";
    let count = tuple::len(sizes);
    if c_uint::try_from(count).is_err() {
        return Err(rt.raise(
            Exc::ValueError,
            format!("The number of samples should be <= {}.", c_uint::MAX),
        ));
    }
    let mut result = Vec::with_capacity(count);
    let mut remaining = total;
    for index in 0..count {
        let item = tuple::item(sizes, index);
        if !is_int(rt, item) {
            return Err(rt.raise(Exc::TypeError, "an integer is required"));
        }
        let size = int::small(item).and_then(|size| usize::try_from(size).ok());
        let Some(size) = size.filter(|&size| size <= remaining) else {
            return Err(rt.raise(Exc::ValueError, MISMATCH));
        };
        remaining -= size;
        result.push(size);
    }
    if remaining != 0 {
        return Err(rt.raise(Exc::ValueError, MISMATCH));
    }
    Ok(result)
}

/// The `dict_size` argument, which must be positive.
fn positive_size(rt: &mut Rt, size: isize) -> PyResult<usize> {
    if size <= 0 {
        return Err(rt.raise(
            Exc::ValueError,
            "dict_size argument should be positive number.",
        ));
    }
    Ok(size as usize)
}

/// A dictionary buffer of `capacity` bytes, `MemoryError` when it cannot be allocated.
fn dictionary_buffer(rt: &mut Rt, capacity: usize) -> PyResult<Vec<u8>> {
    let mut buffer = Vec::new();
    if buffer.try_reserve_exact(capacity).is_err() {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    }
    buffer.resize(capacity, 0);
    Ok(buffer)
}

/// The result of `ZDICT_*`: the dictionary truncated to `length`, or `ZstdError`.
fn dictionary_result(
    rt: &mut Rt,
    mut buffer: Vec<u8>,
    length: usize,
    operation: Operation,
) -> PyResult<Value> {
    // SAFETY: a pure function of the code.
    if unsafe { ffi::ZDICT_isError(length) } != 0 {
        return Err(zstd_error(rt, operation, length));
    }
    buffer.truncate(length);
    bytes::from_bytes(rt, &buffer)
}

static TRAIN_DICT: Signature = Signature {
    name: "train_dict",
    qualified: "_zstd.train_dict",
    params: &["samples_bytes", "samples_sizes", "dict_size"],
    positional_only: 3,
    positional: 3,
    required: 3,
};

fn train_dict(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [samples, sizes, size] = clinic::bind(rt, &TRAIN_DICT, args, names)?;
    let samples = bytes_argument(rt, "train_dict", 1, samples)?;
    let sizes = tuple_argument(rt, "train_dict", 2, sizes)?;
    let size = clinic::ssize(rt, size, 0)?;
    let size = positive_size(rt, size)?;
    let sizes = sample_sizes(rt, samples.len(), sizes)?;
    let mut buffer = dictionary_buffer(rt, size)?;
    let length = release::released(rt, || {
        // SAFETY: the buffer holds `size` bytes, the samples and their sizes are live and
        // consistent (checked above).
        unsafe {
            ffi::ZDICT_trainFromBuffer(
                buffer.as_mut_ptr().cast(),
                size,
                samples.as_ptr().cast(),
                sizes.as_ptr(),
                sizes.len() as c_uint,
            )
        }
    });
    dictionary_result(rt, buffer, length, Operation::TrainDict)
}

static FINALIZE_DICT: Signature = Signature {
    name: "finalize_dict",
    qualified: "_zstd.finalize_dict",
    params: &[
        "custom_dict_bytes",
        "samples_bytes",
        "samples_sizes",
        "dict_size",
        "compression_level",
    ],
    positional_only: 5,
    positional: 5,
    required: 5,
};

fn finalize_dict(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [custom, samples, sizes, size, level] = clinic::bind(rt, &FINALIZE_DICT, args, names)?;
    let custom = bytes_argument(rt, "finalize_dict", 1, custom)?;
    let samples = bytes_argument(rt, "finalize_dict", 2, samples)?;
    let sizes = tuple_argument(rt, "finalize_dict", 3, sizes)?;
    let size = clinic::ssize(rt, size, 0)?;
    let level = as_int(rt, level)?;
    let size = positive_size(rt, size)?;
    let sizes = sample_sizes(rt, samples.len(), sizes)?;
    let mut buffer = dictionary_buffer(rt, size)?;
    let parameters = ffi::DictParams {
        compression_level: level,
        notification_level: 0,
        dict_id: 0,
    };
    let length = release::released(rt, || {
        // SAFETY: as in `train_dict`; the custom content is live.
        unsafe {
            ffi::ZDICT_finalizeDictionary(
                buffer.as_mut_ptr().cast(),
                size,
                custom.as_ptr().cast(),
                custom.len(),
                samples.as_ptr().cast(),
                sizes.as_ptr(),
                sizes.len() as c_uint,
                parameters,
            )
        }
    });
    dictionary_result(rt, buffer, length, Operation::FinalizeDict)
}

static GET_PARAM_BOUNDS: Signature = Signature {
    name: "get_param_bounds",
    qualified: "_zstd.get_param_bounds",
    params: &["parameter", "is_compress"],
    positional_only: 0,
    positional: 2,
    required: 2,
};

fn get_param_bounds(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [parameter, is_compress] = clinic::bind(rt, &GET_PARAM_BOUNDS, args, names)?;
    let parameter = as_int(rt, parameter)?;
    let is_compress = clinic::flag(rt, is_compress, false)?;
    let bounds = parameter_bounds(is_compress, parameter);
    if ffi::is_error(bounds.error) {
        let operation = if is_compress {
            Operation::GetCBounds
        } else {
            Operation::GetDBounds
        };
        return Err(zstd_error(rt, operation, bounds.error));
    }
    let lower = int::from_i64(rt, i64::from(bounds.lower_bound))?;
    let upper = int::from_i64(rt, i64::from(bounds.upper_bound))?;
    tuple::from_slice(rt, &[lower, upper])
}

static GET_FRAME_SIZE: Signature = Signature {
    name: "get_frame_size",
    qualified: "_zstd.get_frame_size",
    params: &["frame_buffer"],
    positional_only: 0,
    positional: 1,
    required: 1,
};

fn get_frame_size(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [frame] = clinic::bind(rt, &GET_FRAME_SIZE, args, names)?;
    let size = buffer::with_bytes(rt, frame, |frame| {
        // SAFETY: the frame bytes are live for the call.
        unsafe { ffi::ZSTD_findFrameCompressedSize(frame.as_ptr().cast(), frame.len()) }
    })?;
    if ffi::is_error(size) {
        let message = format!(
            "Error when finding the compressed size of a Zstandard frame. Ensure the frame_buffer argument starts from the beginning of a frame, and its length is not less than this complete frame. Zstd error message: {}.",
            ffi::error_name(size)
        );
        return Err(raise_error(rt, message));
    }
    int::from_i128(rt, size as i128)
}

static GET_FRAME_INFO: Signature = Signature {
    name: "get_frame_info",
    qualified: "_zstd.get_frame_info",
    params: &["frame_buffer"],
    positional_only: 0,
    positional: 1,
    required: 1,
};

fn get_frame_info(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [frame] = clinic::bind(rt, &GET_FRAME_INFO, args, names)?;
    let (content_size, dict_id) = buffer::with_bytes(rt, frame, |frame| {
        let pointer: *const c_void = frame.as_ptr().cast();
        // SAFETY: the frame bytes are live for both calls.
        unsafe {
            (
                ffi::ZSTD_getFrameContentSize(pointer, frame.len()),
                ffi::ZSTD_getDictID_fromFrame(pointer, frame.len()),
            )
        }
    })?;
    if content_size == ffi::CONTENTSIZE_ERROR {
        return Err(raise_error(
            rt,
            "Error when getting information from the header of a Zstandard frame. Ensure the frame_buffer argument starts from the beginning of a frame, and its length is not less than the frame header (6~18 bytes).",
        ));
    }
    let size = if content_size == ffi::CONTENTSIZE_UNKNOWN {
        Value::NONE
    } else {
        int::from_i128(rt, i128::from(content_size))?
    };
    let dict_id = int::from_i64(rt, i64::from(dict_id))?;
    tuple::from_slice(rt, &[size, dict_id])
}

static SET_PARAMETER_TYPES: Signature = Signature {
    name: "set_parameter_types",
    qualified: "_zstd.set_parameter_types",
    params: &["c_parameter_type", "d_parameter_type"],
    positional_only: 0,
    positional: 2,
    required: 2,
};

fn set_parameter_types(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [c_type, d_type] = clinic::bind(rt, &SET_PARAMETER_TYPES, args, names)?;
    let mut types = [None, None];
    for (slot, (value, name)) in [(c_type, "c_parameter_type"), (d_type, "d_parameter_type")]
        .into_iter()
        .enumerate()
    {
        let Some(ty) = Gc::<Type>::downcast(value) else {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "set_parameter_types() argument '{name}' must be type, not {}",
                    rt.arg_type_name(value)
                ),
            ));
        };
        types[slot] = Some(ty);
    }
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let thread = unsafe { VmThread::from_rt(rt) };
    if let [Some(c_type), Some(d_type)] = types {
        thread.register_type(&C_PARAMETER_TYPE, c_type);
        thread.register_type(&D_PARAMETER_TYPE, d_type);
    }
    Ok(Value::NONE)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("train_dict", NativeFn::Keywords(train_dict)).with_doc(docs::TRAIN_DICT),
    MethodDef::method("finalize_dict", NativeFn::Keywords(finalize_dict))
        .with_doc(docs::FINALIZE_DICT),
    MethodDef::method("get_param_bounds", NativeFn::Keywords(get_param_bounds))
        .with_doc(docs::GET_PARAM_BOUNDS),
    MethodDef::method("get_frame_size", NativeFn::Keywords(get_frame_size))
        .with_doc(docs::GET_FRAME_SIZE),
    MethodDef::method("get_frame_info", NativeFn::Keywords(get_frame_info))
        .with_doc(docs::GET_FRAME_INFO),
    MethodDef::method(
        "set_parameter_types",
        NativeFn::Keywords(set_parameter_types),
    )
    .with_doc(docs::SET_PARAMETER_TYPES),
];

/// Creates a non-subclassable native type of `compression.zstd` once per interpreter.
fn new_type(
    vm: &mut VmThread,
    key: &'static TypeKey,
    name: &'static str,
    doc: &'static str,
    flags: TypeFlags,
    methods: &'static [MethodDef],
) -> PyResult<Gc<Type>> {
    if let Some(ty) = vm.registered_type(key) {
        return Ok(ty);
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name,
            module: PUBLIC_MODULE,
            doc: Some(doc),
            layout: native::layout(0),
            flags,
            methods,
        },
        &[],
    )?;
    vm.register_type(key, ty);
    Ok(ty)
}

/// Adds `ZstdCompressor.CONTINUE`, `FLUSH_BLOCK` and `FLUSH_FRAME` (`ZSTD_EndDirective`).
fn add_end_directives(rt: &mut Rt, ty: Gc<Type>) -> PyResult<()> {
    let namespace = Gc::<pydict::Dict>::downcast(ty.dict.get()).expect("type namespace");
    for (name, value) in [
        ("CONTINUE", ffi::E_CONTINUE),
        ("FLUSH_BLOCK", ffi::E_FLUSH),
        ("FLUSH_FRAME", ffi::E_END),
    ] {
        let key = intern::intern_static(rt, name)?;
        let value = Value::int(i64::from(value)).expect("small constant");
        pydict::setitem(rt, namespace, key, value)?;
    }
    slots::type_modified(rt, ty, slots::Change::Attribute)
}

/// Creates `_zstd`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    // A missing library fails the import, as a missing dependency of CPython's extension does.
    #[cfg(x2_dlopen_zstd)]
    ffi::load_system_library()
        .map_err(|message| vm.rt.raise(objects::Exc::ImportError, message.to_owned()))?;
    let module = crate::module::new(vm, "_zstd")?;
    let doc = string::from_str(&mut vm.rt, docs::MODULE)?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for definition in METHODS {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    let zstd_dict = new_type(
        vm,
        &DICT_TYPE,
        "ZstdDict",
        docs::DICT,
        TypeFlags::NONE,
        dict::METHODS,
    )?;
    let value = zstd_dict.value(&vm.rt);
    crate::module::add(vm, module, "ZstdDict", value)?;
    let fresh = vm.registered_type(&COMPRESSOR_TYPE).is_none();
    let compressor = new_type(
        vm,
        &COMPRESSOR_TYPE,
        "ZstdCompressor",
        docs::COMPRESSOR,
        TypeFlags::NONE,
        compressor::METHODS,
    )?;
    if fresh {
        add_end_directives(&mut vm.rt, compressor)?;
    }
    let value = compressor.value(&vm.rt);
    crate::module::add(vm, module, "ZstdCompressor", value)?;
    let decompressor = new_type(
        vm,
        &DECOMPRESSOR_TYPE,
        "ZstdDecompressor",
        docs::DECOMPRESSOR,
        TypeFlags::NONE,
        decompressor::METHODS,
    )?;
    let value = decompressor.value(&vm.rt);
    crate::module::add(vm, module, "ZstdDecompressor", value)?;
    if vm.registered_type(&ERROR_TYPE).is_none() {
        let base = vm.rt.ty(BuiltinType::Exception).value(&vm.rt);
        let class = super::binascii::new_exception(vm, PUBLIC_MODULE, "ZstdError", base)?;
        let doc = string::from_str(&mut vm.rt, docs::ERROR)?;
        let key = intern::intern_static(&mut vm.rt, "__doc__")?;
        let class_value = class.value(&vm.rt);
        attribute::setattr(&mut vm.rt, class_value, key, doc)?;
        vm.register_type(&ERROR_TYPE, class);
    }
    let error = vm
        .registered_type(&ERROR_TYPE)
        .expect("registered above")
        .value(&vm.rt);
    crate::module::add(vm, module, "ZstdError", error)?;
    // SAFETY: pure queries of the library.
    let (version_number, version, default_level, out_size) = unsafe {
        (
            ffi::ZSTD_versionNumber(),
            CStr::from_ptr(ffi::ZSTD_versionString())
                .to_string_lossy()
                .into_owned(),
            ffi::ZSTD_defaultCLevel(),
            ffi::ZSTD_DStreamOutSize(),
        )
    };
    let value = int::from_i64(&mut vm.rt, i64::from(version_number))?;
    crate::module::add(vm, module, "zstd_version_number", value)?;
    let value = string::from_str(&mut vm.rt, &version)?;
    crate::module::add(vm, module, "zstd_version", value)?;
    let mut constants = vec![
        ("ZSTD_CLEVEL_DEFAULT", i64::from(default_level)),
        ("ZSTD_DStreamOutSize", out_size as i64),
    ];
    constants.extend(
        [
            ("ZSTD_c_compressionLevel", ffi::C_COMPRESSION_LEVEL),
            ("ZSTD_c_windowLog", ffi::C_WINDOW_LOG),
            ("ZSTD_c_hashLog", ffi::C_HASH_LOG),
            ("ZSTD_c_chainLog", ffi::C_CHAIN_LOG),
            ("ZSTD_c_searchLog", ffi::C_SEARCH_LOG),
            ("ZSTD_c_minMatch", ffi::C_MIN_MATCH),
            ("ZSTD_c_targetLength", ffi::C_TARGET_LENGTH),
            ("ZSTD_c_strategy", ffi::C_STRATEGY),
            (
                "ZSTD_c_enableLongDistanceMatching",
                ffi::C_ENABLE_LONG_DISTANCE_MATCHING,
            ),
            ("ZSTD_c_ldmHashLog", ffi::C_LDM_HASH_LOG),
            ("ZSTD_c_ldmMinMatch", ffi::C_LDM_MIN_MATCH),
            ("ZSTD_c_ldmBucketSizeLog", ffi::C_LDM_BUCKET_SIZE_LOG),
            ("ZSTD_c_ldmHashRateLog", ffi::C_LDM_HASH_RATE_LOG),
            ("ZSTD_c_contentSizeFlag", ffi::C_CONTENT_SIZE_FLAG),
            ("ZSTD_c_checksumFlag", ffi::C_CHECKSUM_FLAG),
            ("ZSTD_c_dictIDFlag", ffi::C_DICT_ID_FLAG),
            ("ZSTD_c_nbWorkers", ffi::C_NB_WORKERS),
            ("ZSTD_c_jobSize", ffi::C_JOB_SIZE),
            ("ZSTD_c_overlapLog", ffi::C_OVERLAP_LOG),
            ("ZSTD_d_windowLogMax", ffi::D_WINDOW_LOG_MAX),
            ("ZSTD_fast", 1),
            ("ZSTD_dfast", 2),
            ("ZSTD_greedy", 3),
            ("ZSTD_lazy", 4),
            ("ZSTD_lazy2", 5),
            ("ZSTD_btlazy2", 6),
            ("ZSTD_btopt", 7),
            ("ZSTD_btultra", 8),
            ("ZSTD_btultra2", 9),
        ]
        .map(|(name, value)| (name, i64::from(value))),
    );
    for (name, value) in constants {
        let value = int::from_i64(&mut vm.rt, value)?;
        crate::module::add(vm, module, name, value)?;
    }
    Ok(module)
}

/// Feeds a libzstd streaming call one output window of `output` (`ZSTD_outBuffer`).
fn out_buffer(output: &mut Output) -> ffi::OutBuffer {
    let (dst, size) = output.window();
    ffi::OutBuffer {
        dst: dst.cast(),
        size,
        pos: 0,
    }
}

/// Records the bytes libzstd wrote into the window `out_buffer` gave it.
fn commit(output: &mut Output, out: &ffi::OutBuffer) {
    let left = output.window().1 - out.pos;
    // SAFETY: libzstd initialized the first `out.pos` bytes of the window.
    unsafe { output.commit(left) };
}
