//! `zlib`: DEFLATE compression and decompression in safe Rust with the CPython 3.15 module
//! API (functions, `Compress`/`Decompress` objects, `_ZlibDecompressor`, constants and
//! `zlib.error` messages).
//!
//! Decompression is exact (every valid stream decodes, every invalid one fails with zlib's
//! message). Compressed bytes are valid DEFLATE but may differ from zlib's (ADR 0034).

mod deflate;
mod inflate;

use core::cell::RefCell;

use abi::Value;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Type, TypeFlags, buffer,
    bytes, int, intern, native, string,
};
use vm::{TypeKey, VmThread};

use self::deflate::{Container, Deflater};
use self::inflate::{InflateError, Inflater, Status};
use super::clinic::{self, Signature};

pub use super::binascii::crc32;

/// Registry identity of `zlib.error`.
pub static ERROR_TYPE: TypeKey = TypeKey::new("zlib.error");
/// Registry identity of `zlib.Compress`.
pub static COMPRESS_TYPE: TypeKey = TypeKey::new("zlib.Compress");
/// Registry identity of `zlib.Decompress`.
pub static DECOMPRESS_TYPE: TypeKey = TypeKey::new("zlib.Decompress");
/// Registry identity of `zlib._ZlibDecompressor`.
pub static ZLIB_DECOMPRESSOR_TYPE: TypeKey = TypeKey::new("zlib._ZlibDecompressor");

/// The zlib version reported to Python (the API this module implements).
const VERSION: &str = "1.3.1";
const MAX_WBITS: i32 = 15;
const DEF_MEM_LEVEL: i32 = 8;
const DEF_BUF_SIZE: i32 = 16384;

/// The Adler-32 of `data` continuing from `value` (`adler32(b"", 1) == 1`).
pub fn adler32(data: &[u8], value: u32) -> u32 {
    const MOD: u32 = 65521;
    let mut a = value & 0xffff;
    let mut b = value >> 16;
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= MOD;
        b %= MOD;
    }
    b << 16 | a
}

const fn vm(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: native functions run on the runtime embedded in a `VmThread`.
    unsafe { VmThread::from_rt(rt) }
}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    vm(rt).registered_type(key).expect("zlib initialized")
}

fn error(rt: &mut Rt, message: String) -> Raised {
    let class = registered(rt, &ERROR_TYPE);
    rt.raise_class(class, message)
}

/// `zlib.error` for an inflate failure while `action` (`decompressing data`).
fn inflate_error(rt: &mut Rt, failure: &InflateError, action: &str) -> Raised {
    let message = match failure {
        InflateError::Data(text) => format!("Error -3 while {action}: {text}"),
        InflateError::NeedDict => format!("Error 2 while {action}"),
        InflateError::BadDict => "Error -3 while setting zdict: invalid input data".to_owned(),
    };
    error(rt, message)
}

/// The resolved level of a `level` argument; `None` outside -1..=9.
const fn level_of(level: i32) -> Option<usize> {
    match level {
        -1 => Some(6),
        0..=9 => Some(level as usize),
        _ => None,
    }
}

fn data_of(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    buffer::to_vec(rt, value)
}

// ---- module functions ----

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
    let data = data_of(rt, data)?;
    let value = clinic::u32_mask(rt, value, 1)?;
    int::from_i64(rt, i64::from(adler32(&data, value)))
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
    let data = data_of(rt, data)?;
    let value = clinic::u32_mask(rt, value, 0)?;
    int::from_i64(rt, i64::from(crc32(&data, value)))
}

/// zlib's `adler32_combine`: the Adler-32 of A followed by B, from both sums and `len(B)`.
const fn adler32_combine(adler1: u32, adler2: u32, len2: usize) -> u32 {
    const BASE: u32 = 65521;
    let rem = (len2 % BASE as usize) as u32;
    let mut sum1 = adler1 & 0xffff;
    let mut sum2 = rem * sum1 % BASE;
    sum1 += (adler2 & 0xffff) + BASE - 1;
    sum2 += ((adler1 >> 16) & 0xffff) + ((adler2 >> 16) & 0xffff) + BASE - rem;
    if sum1 >= BASE {
        sum1 -= BASE;
    }
    if sum1 >= BASE {
        sum1 -= BASE;
    }
    if sum2 >= BASE << 1 {
        sum2 -= BASE << 1;
    }
    if sum2 >= BASE {
        sum2 -= BASE;
    }
    sum1 | (sum2 << 16)
}

/// The reflected CRC-32 polynomial.
const CRC_POLY: u32 = 0xedb8_8320;

/// `a * b` modulo the CRC polynomial, both reflected (`a` nonzero).
const fn crc_multmodp(a: u32, mut b: u32) -> u32 {
    let mut m = 1_u32 << 31;
    let mut p = 0;
    loop {
        if a & m != 0 {
            p ^= b;
            if a & (m - 1) == 0 {
                break;
            }
        }
        m >>= 1;
        b = if b & 1 != 0 {
            (b >> 1) ^ CRC_POLY
        } else {
            b >> 1
        };
    }
    p
}

/// `x**(2**n)` modulo the CRC polynomial, for `n` in `0..32`.
static CRC_X2N: [u32; 32] = {
    let mut table = [0_u32; 32];
    let mut p = 1_u32 << 30;
    table[0] = p;
    let mut n = 1;
    while n < 32 {
        p = crc_multmodp(p, p);
        table[n] = p;
        n += 1;
    }
    table
};

/// zlib's `crc32_combine`: the CRC-32 of A followed by B, from both CRCs and `len(B)`.
fn crc32_combine(crc1: u32, crc2: u32, len2: usize) -> u32 {
    let mut p = 1_u32 << 31;
    let mut n = len2;
    let mut k = 3;
    while n != 0 {
        if n & 1 != 0 {
            p = crc_multmodp(CRC_X2N[k & 31], p);
        }
        n >>= 1;
        k += 1;
    }
    crc_multmodp(p, crc1) ^ crc2
}

/// The `len2` argument of the `*_combine` functions: an exact `int`, a C `ssize_t`, not
/// negative.
fn combine_length(rt: &mut Rt, function: &str, value: Value) -> PyResult<usize> {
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
    usize::try_from(length).map_err(|_| rt.raise(Exc::ValueError, "len2 must be non-negative"))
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
    int::from_i64(rt, i64::from(adler32_combine(adler1, adler2, len2)))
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
    int::from_i64(rt, i64::from(crc32_combine(crc1, crc2, len2)))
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
    let data = data_of(rt, data)?;
    let level = clinic::c_int(rt, level, -1)?;
    let wbits = clinic::c_int(rt, wbits, MAX_WBITS)?;
    let (Some(level), Some((container, bits))) = (level_of(level), deflate::parse_wbits(wbits))
    else {
        return Err(error(rt, "Bad compression level".to_owned()));
    };
    let mut deflater = Deflater::new(level, 0, container, bits, None);
    let mut out = deflater.compress(&data);
    out.extend(deflater.flush(deflate::Z_FINISH));
    bytes::from_bytes(rt, &out)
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
    let data = data_of(rt, data)?;
    let wbits = clinic::c_int(rt, wbits, MAX_WBITS)?;
    if clinic::ssize(rt, bufsize, DEF_BUF_SIZE as isize)? < 0 {
        return Err(rt.raise(Exc::ValueError, "bufsize cannot be negative"));
    }
    let Some((wrap, bits)) = inflate::parse_wbits(wbits) else {
        return Err(error(
            rt,
            "Error -2 while preparing to decompress data: inconsistent stream state".to_owned(),
        ));
    };
    let mut inflater = Inflater::new(wrap, bits, None);
    let mut out = Vec::with_capacity(data.len() * 3);
    match inflater.run(&data, &mut out, None) {
        Ok((Status::StreamEnd, _)) => bytes::from_bytes(rt, &out),
        Ok(_) => Err(error(
            rt,
            "Error -5 while decompressing data: incomplete or truncated stream".to_owned(),
        )),
        Err(failure) => Err(inflate_error(rt, &failure, "decompressing data")),
    }
}

// ---- Compress ----

struct Compressor {
    state: RefCell<Deflater>,
}

// SAFETY: the payload owns only Rust buffers; no GC references.
unsafe impl native::NativeObject for Compressor {}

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
    let level = clinic::c_int(rt, level, -1)?;
    let method = clinic::c_int(rt, method, 8)?;
    let wbits = clinic::c_int(rt, wbits, MAX_WBITS)?;
    let mem_level = clinic::c_int(rt, mem_level, DEF_MEM_LEVEL)?;
    let strategy = clinic::c_int(rt, strategy, 0)?;
    let zdict = if zdict.is_missing() || zdict.is_none() {
        None
    } else {
        Some(data_of(rt, zdict)?)
    };
    let parsed = deflate::parse_wbits(wbits);
    let (Some(level), Some((container, bits)), 8, 1..=9, 0..=4) =
        (level_of(level), parsed, method, mem_level, strategy)
    else {
        return Err(rt.raise(Exc::ValueError, "Invalid initialization option"));
    };
    if zdict.is_some() && container == Container::Gzip {
        return Err(rt.raise(Exc::ValueError, "Invalid dictionary"));
    }
    let deflater = Deflater::new(level, strategy, container, bits, zdict.as_deref());
    let ty = registered(rt, &COMPRESS_TYPE);
    native::alloc(
        rt,
        ty,
        Compressor {
            state: RefCell::new(deflater),
        },
    )
}

fn compressor(value: &Value) -> &Compressor {
    native::get::<Compressor>(value).expect("method descriptor validates the receiver")
}

fn compress_method(rt: &mut Rt, this: Value, data: Value) -> PyResult<Value> {
    let data = data_of(rt, data)?;
    let output = {
        let mut state = compressor(&this).state.borrow_mut();
        if state.finished() {
            None
        } else {
            Some(state.compress(&data))
        }
    };
    match output {
        Some(output) => bytes::from_bytes(rt, &output),
        None => Err(error(
            rt,
            "Error -2 while compressing data: inconsistent stream state".to_owned(),
        )),
    }
}

fn flush_method(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let mode = match args {
        [] => deflate::Z_FINISH,
        [mode] => clinic::c_int(rt, *mode, deflate::Z_FINISH)?,
        _ => unreachable!("arity checked by the descriptor"),
    };
    if mode == deflate::Z_NO_FLUSH {
        return bytes::from_bytes(rt, &[]);
    }
    let output = {
        let mut state = compressor(&this).state.borrow_mut();
        if state.finished() || !(deflate::Z_NO_FLUSH..=deflate::Z_BLOCK).contains(&mode) {
            None
        } else {
            Some(state.flush(mode))
        }
    };
    match output {
        Some(output) => bytes::from_bytes(rt, &output),
        None => Err(error(
            rt,
            "Error -2 while flushing: inconsistent stream state".to_owned(),
        )),
    }
}

fn compress_copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = compressor(&this).state.borrow().clone();
    if state.finished() {
        return Err(rt.raise(Exc::ValueError, "Inconsistent stream state"));
    }
    let ty = registered(rt, &COMPRESS_TYPE);
    native::alloc(
        rt,
        ty,
        Compressor {
            state: RefCell::new(state),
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
    inflater: Inflater,
    unused_data: Vec<u8>,
    unconsumed_tail: Vec<u8>,
    eof: bool,
}

struct Decompressor {
    state: RefCell<DecompressState>,
}

// SAFETY: the payload owns only Rust buffers; no GC references.
unsafe impl native::NativeObject for Decompressor {}

static DECOMPRESSOBJ: Signature = Signature {
    name: "decompressobj",
    qualified: "zlib.decompressobj",
    params: &["wbits", "zdict"],
    positional_only: 0,
    positional: 2,
    required: 0,
};

/// The `zdict` of a decompressor: any buffer (`TypeError` otherwise); absent or empty is
/// no dictionary.
fn decompress_dictionary(rt: &mut Rt, zdict: Value) -> PyResult<Option<Vec<u8>>> {
    if zdict.is_missing() {
        return Ok(None);
    }
    match buffer::to_vec(rt, zdict) {
        Ok(data) if data.is_empty() => Ok(None),
        Ok(data) => Ok(Some(data)),
        Err(raised) => {
            if !rt.catch(Exc::TypeError) {
                return Err(raised);
            }
            Err(rt.raise(
                Exc::TypeError,
                "zdict argument must support the buffer protocol",
            ))
        }
    }
}

fn decompressobj(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [wbits, zdict] = clinic::bind(rt, &DECOMPRESSOBJ, args, names)?;
    let wbits = clinic::c_int(rt, wbits, MAX_WBITS)?;
    let zdict = decompress_dictionary(rt, zdict)?;
    let Some((wrap, bits)) = inflate::parse_wbits(wbits) else {
        return Err(rt.raise(Exc::ValueError, "Invalid initialization option"));
    };
    let ty = registered(rt, &DECOMPRESS_TYPE);
    native::alloc(
        rt,
        ty,
        Decompressor {
            state: RefCell::new(DecompressState {
                inflater: Inflater::new(wrap, bits, zdict),
                unused_data: Vec::new(),
                unconsumed_tail: Vec::new(),
                eof: false,
            }),
        },
    )
}

fn decompressor(value: &Value) -> &Decompressor {
    native::get::<Decompressor>(value).expect("method descriptor validates the receiver")
}

static DECOMPRESS_METHOD: Signature = Signature {
    name: "decompress",
    qualified: "decompress",
    params: &["data", "max_length"],
    positional_only: 1,
    positional: 2,
    required: 1,
};

/// One decompression step of a `Decompress` object; `limit` caps the output.
fn run_decompress(
    state: &mut DecompressState,
    data: &[u8],
    limit: Option<usize>,
) -> Result<Vec<u8>, InflateError> {
    let mut out = Vec::new();
    if state.eof {
        state.unused_data.extend_from_slice(data);
        state.unconsumed_tail.clear();
        return Ok(out);
    }
    let (status, rest) = state.inflater.run(data, &mut out, limit)?;
    match status {
        Status::StreamEnd => {
            state.eof = true;
            state.unused_data.extend_from_slice(&rest);
            state.unconsumed_tail.clear();
        }
        Status::OutputFull => state.unconsumed_tail = rest,
        Status::NeedInput => state.unconsumed_tail.clear(),
    }
    Ok(out)
}

fn decompress_method(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, max_length] = clinic::bind(rt, &DECOMPRESS_METHOD, args, names)?;
    let data = data_of(rt, data)?;
    let max_length = clinic::ssize(rt, max_length, 0)?;
    if max_length < 0 {
        return Err(rt.raise(Exc::ValueError, "max_length cannot be negative"));
    }
    let limit = (max_length > 0).then_some(max_length as usize);
    let result = run_decompress(&mut decompressor(&this).state.borrow_mut(), &data, limit);
    match result {
        Ok(out) => bytes::from_bytes(rt, &out),
        Err(failure) => Err(inflate_error(rt, &failure, "decompressing data")),
    }
}

fn decompress_flush(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    if let [length] = args {
        let length = clinic::ssize(rt, *length, DEF_BUF_SIZE as isize)?;
        if length <= 0 {
            return Err(rt.raise(Exc::ValueError, "length must be greater than zero"));
        }
    }
    let result = {
        let mut state = decompressor(&this).state.borrow_mut();
        let tail = core::mem::take(&mut state.unconsumed_tail);
        run_decompress(&mut state, &tail, None)
    };
    match result {
        Ok(out) => bytes::from_bytes(rt, &out),
        Err(failure) => Err(inflate_error(rt, &failure, "flushing")),
    }
}

fn decompress_copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let copy = {
        let state = decompressor(&this).state.borrow();
        DecompressState {
            inflater: state.inflater.clone(),
            unused_data: state.unused_data.clone(),
            unconsumed_tail: state.unconsumed_tail.clone(),
            eof: state.eof,
        }
    };
    let ty = registered(rt, &DECOMPRESS_TYPE);
    native::alloc(
        rt,
        ty,
        Decompressor {
            state: RefCell::new(copy),
        },
    )
}

fn decompress_deepcopy(rt: &mut Rt, this: Value, _memo: Value) -> PyResult<Value> {
    decompress_copy(rt, this)
}

fn unused_data(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let data = decompressor(&this).state.borrow().unused_data.clone();
    bytes::from_bytes(rt, &data)
}

fn unconsumed_tail(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let data = decompressor(&this).state.borrow().unconsumed_tail.clone();
    bytes::from_bytes(rt, &data)
}

fn eof(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(decompressor(&this).state.borrow().eof))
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

struct ZlibState {
    inflater: Inflater,
    input: Vec<u8>,
    unused_data: Vec<u8>,
    eof: bool,
    needs_input: bool,
}

struct ZlibDecompressor {
    state: RefCell<ZlibState>,
}

// SAFETY: the payload owns only Rust buffers; no GC references.
unsafe impl native::NativeObject for ZlibDecompressor {}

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
    let zdict = decompress_dictionary(rt, zdict)?;
    let Some((wrap, bits)) = inflate::parse_wbits(wbits) else {
        return Err(rt.raise(Exc::ValueError, "Invalid initialization option"));
    };
    let ty = Gc::<Type>::downcast(class).expect("constructor receives its class");
    native::alloc(
        rt,
        ty,
        ZlibDecompressor {
            state: RefCell::new(ZlibState {
                inflater: Inflater::new(wrap, bits, zdict),
                input: Vec::new(),
                unused_data: Vec::new(),
                eof: false,
                needs_input: true,
            }),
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

fn zlib_decompress(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, max_length] = clinic::bind(rt, &ZLIB_DECOMPRESS_METHOD, args, names)?;
    let data = data_of(rt, data)?;
    let max_length = clinic::ssize(rt, max_length, -1)?;
    let limit = (max_length >= 0).then_some(max_length as usize);
    let result = {
        let mut state = zlib_decompressor(&this).state.borrow_mut();
        if state.eof {
            None
        } else {
            let mut input = core::mem::take(&mut state.input);
            input.extend_from_slice(&data);
            let mut out = Vec::new();
            let outcome = if limit == Some(0) {
                Ok((Status::OutputFull, input))
            } else {
                state.inflater.run(&input, &mut out, limit)
            };
            Some(outcome.map(|(status, rest)| {
                match status {
                    Status::StreamEnd => {
                        state.eof = true;
                        state.needs_input = false;
                        state.unused_data = rest;
                    }
                    Status::NeedInput => state.needs_input = true,
                    Status::OutputFull => {
                        state.needs_input = rest.is_empty();
                        state.input = rest;
                    }
                }
                out
            }))
        }
    };
    match result {
        None => Err(rt.raise(Exc::EOFError, "End of stream already reached")),
        Some(Ok(out)) => bytes::from_bytes(rt, &out),
        Some(Err(failure)) => Err(inflate_error(rt, &failure, "decompressing data")),
    }
}

fn zlib_eof(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(
        zlib_decompressor(&this).state.borrow().eof,
    ))
}

fn zlib_needs_input(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(
        zlib_decompressor(&this).state.borrow().needs_input,
    ))
}

fn zlib_unused_data(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let data = zlib_decompressor(&this).state.borrow().unused_data.clone();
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

static METHODS: &[MethodDef] = &[
    MethodDef::method("adler32", NativeFn::Keywords(adler32_function)).with_doc(
        "adler32($module, data, value=1, /)\n--\n\nCompute an Adler-32 checksum of data.",
    ),
    MethodDef::method("adler32_combine", NativeFn::Keywords(adler32_combine_function)).with_doc(
        "adler32_combine($module, adler1, adler2, len2, /)\n--\n\nCombine two Adler-32 checksums into one.\n\n  adler1\n    Adler-32 checksum for sequence A\n  adler2\n    Adler-32 checksum for sequence B\n  len2\n    Length of sequence B\n\nGiven the Adler-32 checksum 'adler1' of a sequence A and the\nAdler-32 checksum 'adler2' of a sequence B of length 'len2',\nreturn the Adler-32 checksum of A and B concatenated.",
    ),
    MethodDef::method("crc32", NativeFn::Keywords(crc32_function))
        .with_doc("crc32($module, data, value=0, /)\n--\n\nCompute a CRC-32 checksum of data."),
    MethodDef::method("crc32_combine", NativeFn::Keywords(crc32_combine_function)).with_doc(
        "crc32_combine($module, crc1, crc2, len2, /)\n--\n\nCombine two CRC-32 checksums into one.\n\n  crc1\n    CRC-32 checksum for sequence A\n  crc2\n    CRC-32 checksum for sequence B\n  len2\n    Length of sequence B\n\nGiven the CRC-32 checksum 'crc1' of a sequence A and the\nCRC-32 checksum 'crc2' of a sequence B of length 'len2',\nreturn the CRC-32 checksum of A and B concatenated.",
    ),
    MethodDef::method("__getattr__", NativeFn::Keywords(module_getattr))
        .with_doc("Module __getattr__"),
    MethodDef::method("compress", NativeFn::Keywords(compress)).with_doc(
        "compress($module, data, /, level=Z_DEFAULT_COMPRESSION, wbits=MAX_WBITS)\n--\n\nReturns a bytes object containing compressed data.",
    ),
    MethodDef::method("decompress", NativeFn::Keywords(decompress)).with_doc(
        "decompress($module, data, /, wbits=MAX_WBITS, bufsize=DEF_BUF_SIZE)\n--\n\nReturns a bytes object containing the uncompressed data.",
    ),
    MethodDef::method("compressobj", NativeFn::Keywords(compressobj))
        .with_doc("compressobj($module, /, level=Z_DEFAULT_COMPRESSION, method=DEFLATED,\n            wbits=MAX_WBITS, memLevel=DEF_MEM_LEVEL,\n            strategy=Z_DEFAULT_STRATEGY, zdict=<unrepresentable>)\n--\n\nReturn a compressor object."),
    MethodDef::method("decompressobj", NativeFn::Keywords(decompressobj)).with_doc(
        "decompressobj($module, /, wbits=MAX_WBITS, zdict=b\'\')\n--\n\nReturn a decompressor object.",
    ),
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
        ("DEFLATED", 8),
        ("DEF_MEM_LEVEL", DEF_MEM_LEVEL),
        ("DEF_BUF_SIZE", DEF_BUF_SIZE),
        ("Z_NO_COMPRESSION", 0),
        ("Z_BEST_SPEED", 1),
        ("Z_BEST_COMPRESSION", 9),
        ("Z_DEFAULT_COMPRESSION", -1),
        ("Z_FILTERED", deflate::Z_FILTERED),
        ("Z_HUFFMAN_ONLY", deflate::Z_HUFFMAN_ONLY),
        ("Z_RLE", deflate::Z_RLE),
        ("Z_FIXED", deflate::Z_FIXED),
        ("Z_DEFAULT_STRATEGY", 0),
        ("Z_NO_FLUSH", deflate::Z_NO_FLUSH),
        ("Z_PARTIAL_FLUSH", deflate::Z_PARTIAL_FLUSH),
        ("Z_SYNC_FLUSH", deflate::Z_SYNC_FLUSH),
        ("Z_FULL_FLUSH", deflate::Z_FULL_FLUSH),
        ("Z_FINISH", deflate::Z_FINISH),
        ("Z_BLOCK", deflate::Z_BLOCK),
        ("Z_TREES", 6),
    ] {
        let value = Value::int(i64::from(value)).expect("small constant");
        crate::module::add(vm, module, name, value)?;
    }
    for name in ["ZLIB_VERSION", "ZLIB_RUNTIME_VERSION"] {
        let value = string::from_str(&mut vm.rt, VERSION)?;
        crate::module::add(vm, module, name, value)?;
    }
    Ok(module)
}
