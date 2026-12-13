//! `PyFloat_*`, the `Float` mirror kind, `_Py_HashDouble` and the `PyOS` string/double
//! conversions (`Python/pystrtod.c`).
//!
//! A float mirror is a real `PyFloatObject`: `ob_fval` holds the value, so the inline
//! `PyFloat_AS_DOUBLE` reads it directly. Float subclass instances (Python subclasses and C
//! subtypes such as numpy's `float64`) have a `Float` mirror too, sized by the C type's
//! `tp_basicsize`; a C-primary instance (allocated by `tp_alloc`, its `ob_fval` written by C)
//! becomes an x2 float-subclass instance at its first crossing.

use core::ffi::{CStr, c_char, c_int};
use core::fmt::Write as _;
use core::ptr::null_mut;

use abi::Value;
use objects::string::Str;
use objects::{
    BuiltinType, Exc, Gc, PyResult, Rt, TypeFlags, buffer, bytes, call, float, number, repr,
};

use crate::ffi::{PyFloatObject, PyObject};
use crate::long::{bad_internal, kind_size, raise_class_for_c, raise_for_c, sys_attribute};
use crate::mirror::{self, KindOps, MirrorFlags, MirrorKind};

// -------------------------------------------------------------------------------------------
// The Float mirror kind.

fn float_size(rt: &Rt, value: Value) -> usize {
    if value.is_float() {
        // An exact float: `PyFloat_Type`'s struct.
        return size_of::<PyFloatObject>();
    }
    kind_size(rt, value, size_of::<PyFloatObject>())
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "the `KindOps::init` signature is fallible"
)]
unsafe fn float_init(rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    // SAFETY: a Float mirror is at least a `PyFloatObject`.
    unsafe { (*op.cast::<PyFloatObject>()).ob_fval = float::value_of(rt, value) };
    Ok(())
}

/// The x2 value of a C-primary float subtype instance: its type with the stored `ob_fval`.
unsafe fn float_bind(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    // SAFETY: a Float object is at least a `PyFloatObject`; its type pointer is valid.
    let (number, ty) = unsafe {
        (
            (*op.cast::<PyFloatObject>()).ob_fval,
            mirror::type_of_c((*op).ob_type),
        )
    };
    match ty {
        Some(ty) => float::new_subclass(rt, ty, number),
        None => Err(rt.raise(Exc::SystemError, "the type of a C object is not ready")),
    }
}

static FLOAT_OPS: KindOps = KindOps {
    size: float_size,
    init: float_init,
    bind: Some(float_bind),
    refresh: None,
    clear: None,
    live_size: None,
    set_live_size: None,
};

/// Registers the `Float` kind.
pub(crate) fn init() {
    // SAFETY: called once from `crate::init` on the interpreter thread.
    unsafe { mirror::register_kind(MirrorKind::Float, &FLOAT_OPS) };
}

// -------------------------------------------------------------------------------------------
// Construction and conversion.

/// `PyFloat_FromDouble`: new float.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFloat_FromDouble(value: f64) -> *mut PyObject {
    let v = Value::from_f64(value);
    // SAFETY: exported-function contract (interpreter thread, after init); an immediate float.
    if let Some(op) = unsafe { mirror::fresh_immediate_cached(v) } {
        return op;
    }
    // SAFETY: as above.
    unsafe { mirror::fresh_immediate(crate::rt(), v) }
}

/// `PyFloat_AsDouble`: the value of a float (subclass storage included), else `__float__`,
/// else `__index__`; -1.0 with an exception on failure.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFloat_AsDouble(op: *mut PyObject) -> f64 {
    // Fast path for bound or immediate float mirrors (`ob_fval` is authoritative and immutable).
    if !op.is_null()
        // SAFETY: valid object (caller contract).
        && unsafe { mirror::has_head(op) }
    {
        // SAFETY: headed object.
        let head = unsafe { mirror::head(op) };
        // SAFETY: head is valid.
        let (tag, kind, flags) = unsafe { ((*head).tag, (*head).kind, (*head).flags) };
        if tag == mirror::HEAD_TAG_OBJECT
            && kind == MirrorKind::Float
            && flags & (MirrorFlags::BOUND | MirrorFlags::IMMEDIATE) != 0
        {
            // SAFETY: a bound or immediate Float mirror is at least a `PyFloatObject`.
            return unsafe { (*op.cast::<PyFloatObject>()).ob_fval };
        }
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if op.is_null() {
        raise_for_c(
            rt,
            Exc::TypeError,
            "bad argument type for built-in operation",
        );
        return -1.0;
    }
    // SAFETY: valid object.
    unsafe { mirror::value(rt, op) }
        .and_then(|v| number::as_f64(rt, v))
        .unwrap_or(-1.0)
}

/// `PyFloat_FromString`: `float(text)` for a str, bytes, bytearray or other buffer.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFloat_FromString(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object.
    let Ok(value) = (unsafe { mirror::value(rt, op) }) else {
        return null_mut();
    };
    let text = rt.has_type_flags(value, TypeFlags::STR_SUBCLASS)
        || rt.has_type_flags(value, TypeFlags::BYTES_SUBCLASS)
        || rt.has_type_flags(value, TypeFlags::BYTEARRAY_SUBCLASS);
    let result = if text {
        call_float(rt, value)
    } else {
        from_buffer(rt, value)
    };
    // SAFETY: as above.
    unsafe { mirror::ret(rt, result) }
}

/// `float(value)`.
fn call_float(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let float_type = rt.ty(BuiltinType::Float).value(rt);
    call::call(rt, float_type, &[value], Value::NONE)
}

/// `PyFloat_FromString` of any other bytes-like object: its bytes are parsed, and errors name
/// the original object, as CPython; objects without the buffer protocol are a `TypeError`.
fn from_buffer(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let contents = match buffer::to_vec(rt, value) {
        Ok(contents) => contents,
        Err(raised) => {
            if !rt.pending_matches(Exc::TypeError) {
                return Err(raised);
            }
            rt.clear_exception();
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "float() argument must be a string or a real number, not '{}'",
                    rt.type_name(value)
                ),
            ));
        }
    };
    let copy = bytes::from_bytes(rt, &contents)?;
    match call_float(rt, copy) {
        Err(_) if rt.pending_matches(Exc::ValueError) => {
            rt.clear_exception();
            let shown = repr::repr(rt, value)?;
            let shown = Gc::<Str>::downcast(shown).map_or_default(|s| s.to_string());
            Err(rt.raise(
                Exc::ValueError,
                format!("could not convert string to float: {shown}"),
            ))
        }
        result => result,
    }
}

/// `PyFloat_GetMax`: `DBL_MAX`.
#[unsafe(no_mangle)]
pub const extern "C" fn PyFloat_GetMax() -> f64 {
    f64::MAX
}

/// `PyFloat_GetMin`: `DBL_MIN` (the smallest normal double).
#[unsafe(no_mangle)]
pub const extern "C" fn PyFloat_GetMin() -> f64 {
    f64::MIN_POSITIVE
}

/// `PyFloat_GetInfo`: `sys.float_info`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFloat_GetInfo() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { sys_attribute(rt, "float_info") }
}

// -------------------------------------------------------------------------------------------
// Packing (Objects/floatobject.c).

/// Writes `bytes` (big-endian order) to `p`, reversed when `le`.
///
/// # Safety
/// `p` has `bytes.len()` writable bytes.
unsafe fn store(p: *mut c_char, bytes: &[u8], le: c_int) {
    for (index, &byte) in bytes.iter().enumerate() {
        let at = if le != 0 {
            bytes.len() - 1 - index
        } else {
            index
        };
        // SAFETY: caller contract.
        unsafe { *p.add(at).cast::<u8>() = byte };
    }
}

/// Reads `N` bytes from `p` as big-endian order (reversing when `le`).
///
/// # Safety
/// `p` has `N` readable bytes.
unsafe fn load<const N: usize>(p: *const c_char, le: c_int) -> [u8; N] {
    let mut out = [0_u8; N];
    for (index, slot) in out.iter_mut().enumerate() {
        let at = if le != 0 { N - 1 - index } else { index };
        // SAFETY: caller contract.
        *slot = unsafe { *p.add(at).cast::<u8>() };
    }
    out
}

/// The IEEE half-precision bits of `x`, or `None` on overflow (CPython's algorithm,
/// including its NaN payload rule).
fn half_bits(x: f64) -> Option<u16> {
    let (sign, exponent, mut bits): (u16, i32, u16);
    if x == 0.0 {
        sign = u16::from(x.is_sign_negative());
        exponent = 0;
        bits = 0;
    } else if x.is_infinite() {
        sign = u16::from(x < 0.0);
        exponent = 0x1f;
        bits = 0;
    } else if x.is_nan() {
        sign = u16::from(x.is_sign_negative());
        exponent = 0x1f;
        bits = ((x.to_bits() & 0x000f_fc00_0000_0000) >> 42) as u16;
        if bits == 0 {
            bits = 1 << 9;
        }
    } else {
        sign = u16::from(x < 0.0);
        let magnitude = x.abs();
        let (mut f, mut e) = frexp(magnitude);
        f *= 2.0;
        e -= 1;
        if e >= 16 {
            return None;
        } else if e < -25 {
            f = 0.0;
            e = 0;
        } else if e < -14 {
            f = ldexp(f, 14 + e);
            e = 0;
        } else {
            e += 15;
            f -= 1.0;
        }
        f *= 1024.0;
        let mut truncated = f as u16;
        let rest = f - f64::from(truncated);
        if rest > 0.5 || (rest == 0.5 && truncated % 2 == 1) {
            truncated += 1;
            if truncated == 1024 {
                truncated = 0;
                e += 1;
                if e == 31 {
                    return None;
                }
            }
        }
        exponent = e;
        bits = truncated;
    }
    Some(bits | (exponent as u16) << 10 | sign << 15)
}

/// `frexp`: `x = f * 2**e` with `0.5 <= f < 1` (finite, non-zero `x`).
fn frexp(x: f64) -> (f64, i32) {
    let bits = x.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    if exponent == 0 {
        // Subnormal: scale into the normal range first.
        let (f, e) = frexp(x * f64::from_bits(0x4350_0000_0000_0000)); // 2**54
        return (f, e - 54);
    }
    let f = f64::from_bits((bits & !(0x7ff << 52)) | (1022 << 52));
    (f, exponent - 1022)
}

/// `ldexp`: `x * 2**e`, exactly when representable.
fn ldexp(x: f64, e: i32) -> f64 {
    let mut result = x;
    let mut e = e;
    while e > 1000 {
        result *= f64::from_bits(0x7e70_0000_0000_0000); // 2**1000
        e -= 1000;
    }
    while e < -1000 {
        result *= f64::from_bits(0x0170_0000_0000_0000); // 2**-1000
        e += 1000;
    }
    result * f64::from_bits(((1023 + e) as u64) << 52)
}

/// `PyFloat_Pack2`: IEEE binary16; 0, or -1 with `OverflowError`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFloat_Pack2(x: f64, p: *mut c_char, le: c_int) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if let Some(bits) = half_bits(x) {
        // SAFETY: two writable bytes (caller contract).
        unsafe { store(p, &bits.to_be_bytes(), le) };
        0
    } else {
        raise_for_c(
            rt,
            Exc::OverflowError,
            "float too large to pack with e format",
        );
        -1
    }
}

/// `PyFloat_Pack4`: IEEE binary32; 0, or -1 with `OverflowError`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFloat_Pack4(x: f64, p: *mut c_char, le: c_int) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let mut y = x as f32;
    if y.is_infinite() && !x.is_infinite() {
        raise_for_c(
            rt,
            Exc::OverflowError,
            "float too large to pack with f format",
        );
        return -1;
    }
    if x.is_nan() && x.to_bits() & (1 << 51) == 0 {
        // A signalling NaN stays signalling.
        let mut bits = y.to_bits();
        if bits & 0x3f_ffff != 0 {
            bits &= !(1 << 22);
        }
        y = f32::from_bits(bits);
    }
    // SAFETY: four writable bytes.
    unsafe { store(p, &y.to_bits().to_be_bytes(), le) };
    0
}

/// `PyFloat_Pack8`: IEEE binary64; always 0.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFloat_Pack8(x: f64, p: *mut c_char, le: c_int) -> c_int {
    // SAFETY: eight writable bytes (caller contract).
    unsafe { store(p, &x.to_bits().to_be_bytes(), le) };
    0
}

/// `PyFloat_Unpack2`: the double of IEEE binary16 bytes.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFloat_Unpack2(p: *const c_char, le: c_int) -> f64 {
    // SAFETY: two readable bytes (caller contract).
    let bytes = unsafe { load::<2>(p, le) };
    let sign = bytes[0] >> 7 & 1;
    let mut e = i32::from((bytes[0] & 0x7c) >> 2);
    let f = u32::from(bytes[0] & 0x03) << 8 | u32::from(bytes[1]);
    if e == 0x1f {
        if f == 0 {
            return if sign != 0 {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            };
        }
        let base: u64 = if sign != 0 {
            0xfff0_0000_0000_0000
        } else {
            0x7ff0_0000_0000_0000
        };
        return f64::from_bits(base + (u64::from(f) << 42));
    }
    let mut x = f64::from(f) / 1024.0;
    if e == 0 {
        e = -14;
    } else {
        x += 1.0;
        e -= 15;
    }
    let x = ldexp(x, e);
    if sign != 0 { -x } else { x }
}

/// `PyFloat_Unpack4`: the double of IEEE binary32 bytes (signalling NaNs stay signalling).
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFloat_Unpack4(p: *const c_char, le: c_int) -> f64 {
    // SAFETY: four readable bytes (caller contract).
    let bits = u32::from_be_bytes(unsafe { load::<4>(p, le) });
    let x = f32::from_bits(bits);
    if x.is_nan() && bits & (1 << 22) == 0 {
        let y = f64::from(x);
        return f64::from_bits(y.to_bits() & !(1 << 51));
    }
    f64::from(x)
}

/// `PyFloat_Unpack8`: the double of IEEE binary64 bytes.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFloat_Unpack8(p: *const c_char, le: c_int) -> f64 {
    // SAFETY: eight readable bytes (caller contract).
    f64::from_bits(u64::from_be_bytes(unsafe { load::<8>(p, le) }))
}

// -------------------------------------------------------------------------------------------
// Hashing.

/// CPython's `Py_HashPointer`: the address rotated right by 4 bits.
const fn hash_pointer(address: usize) -> isize {
    let hash = address.rotate_right(4) as isize;
    if hash == -1 { -2 } else { hash }
}

/// `_Py_HashDouble`: the numeric hash of `v`; a NaN hashes as the address of `inst`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _Py_HashDouble(inst: *mut PyObject, v: f64) -> isize {
    if v.is_nan() {
        return hash_pointer(inst.addr());
    }
    float::hash(v) as isize
}

// -------------------------------------------------------------------------------------------
// PyOS_string_to_double.

/// The length of the longest prefix `_Py_dg_strtod` accepts (sign, digits with at most one
/// point, an optional exponent), or 0.
fn decimal_prefix(bytes: &[u8]) -> usize {
    let at = |i: usize| bytes.get(i).copied().unwrap_or(0);
    let mut i = 0;
    if matches!(at(i), b'+' | b'-') {
        i += 1;
    }
    let mut digits = 0;
    while at(i).is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    if at(i) == b'.' {
        i += 1;
        while at(i).is_ascii_digit() {
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return 0;
    }
    if matches!(at(i), b'e' | b'E') {
        let mut j = i + 1;
        if matches!(at(j), b'+' | b'-') {
            j += 1;
        }
        if at(j).is_ascii_digit() {
            while at(j).is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }
    i
}

/// `_Py_parse_inf_or_nan`: `(value, length)`, length 0 when there is no match.
fn inf_or_nan(bytes: &[u8]) -> (f64, usize) {
    let (negative, start) = match bytes.first() {
        Some(b'-') => (true, 1),
        Some(b'+') => (false, 1),
        _ => (false, 0),
    };
    let rest = &bytes[start..];
    let matches = |word: &str| {
        rest.len() >= word.len() && rest[..word.len()].eq_ignore_ascii_case(word.as_bytes())
    };
    if matches("inf") {
        let tail = &rest[3..];
        let length = if tail.len() >= 5 && tail[..5].eq_ignore_ascii_case(b"inity") {
            8
        } else {
            3
        };
        let value = if negative {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
        (value, start + length)
    } else if matches("nan") {
        let value = if negative { -f64::NAN } else { f64::NAN };
        (value, start + 3)
    } else {
        (-1.0, 0)
    }
}

/// `_PyOS_ascii_strtod`: `(value, consumed, overflow)`.
fn ascii_strtod(bytes: &[u8]) -> (f64, usize, bool) {
    let length = decimal_prefix(bytes);
    if length == 0 {
        let (value, length) = inf_or_nan(bytes);
        return (value, length, false);
    }
    let text = core::str::from_utf8(&bytes[..length]).unwrap_or("0");
    let value: f64 = text.parse().unwrap_or(0.0);
    (value, length, value.is_infinite())
}

/// `PyOS_string_to_double`: parses a double; with `endptr`, a valid prefix is enough.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyOS_string_to_double(
    text: *const c_char,
    endptr: *mut *mut c_char,
    overflow_exception: *mut PyObject,
) -> f64 {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a NUL-terminated string (caller contract).
    let bytes = unsafe { CStr::from_ptr(text) }.to_bytes();
    let (value, consumed, overflow) = ascii_strtod(bytes);
    let shown = || String::from_utf8_lossy(&bytes[..bytes.len().min(200)]).into_owned();
    let result = if (endptr.is_null() && consumed != bytes.len()) || consumed == 0 {
        let message = format!("could not convert string to float: '{}'", shown());
        raise_for_c(rt, Exc::ValueError, message);
        -1.0
    } else if overflow && !overflow_exception.is_null() {
        let message = format!("value too large to convert to float: '{}'", shown());
        // SAFETY: a valid exception class object (caller contract).
        if let Ok(class) = unsafe { mirror::value(rt, overflow_exception) } {
            match Gc::<objects::Type>::downcast(class) {
                Some(class) => raise_class_for_c(rt, class, message),
                None => raise_for_c(rt, Exc::SystemError, "exception is not a class"),
            }
        }
        -1.0
    } else {
        value
    };
    if !endptr.is_null() {
        // SAFETY: an offset inside the string.
        unsafe { *endptr = text.add(consumed).cast_mut() };
    }
    result
}

// -------------------------------------------------------------------------------------------
// PyOS_double_to_string.

/// `Py_DTSF_SIGN`.
const DTSF_SIGN: c_int = 0x01;
/// `Py_DTSF_ADD_DOT_0`.
const DTSF_ADD_DOT_0: c_int = 0x02;
/// `Py_DTSF_ALT`.
const DTSF_ALT: c_int = 0x04;
/// `Py_DTSF_NO_NEG_0`.
const DTSF_NO_NEG_0: c_int = 0x08;
/// `Py_DTST_FINITE`.
const DTST_FINITE: c_int = 0;
/// `Py_DTST_INFINITE`.
const DTST_INFINITE: c_int = 1;
/// `Py_DTST_NAN`.
const DTST_NAN: c_int = 2;

/// The correctly rounded decimal digits of `|x|` as `_Py_dg_dtoa` returns them:
/// `(digits without trailing zeros, decimal point position)`.
///
/// Mode 0: shortest round-trip digits; mode 2: `ndigits` significant digits; mode 3:
/// `ndigits` digits after the point. Zero gives `("0", 1)`; a mode-3 result that rounds to
/// zero gives `("", -ndigits)`.
fn dtoa(x: f64, mode: c_int, ndigits: i32) -> (String, i32) {
    let x = x.abs();
    if x == 0.0 {
        return ("0".to_owned(), 1);
    }
    let from_exponent = |text: String| {
        let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
        let exponent: i32 = exponent.parse().unwrap_or(0);
        let mut digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
        while digits.len() > 1 && digits.ends_with('0') {
            digits.pop();
        }
        (digits, exponent + 1)
    };
    match mode {
        0 => from_exponent(format!("{x:e}")),
        2 => {
            let precision = (ndigits.max(1) - 1) as usize;
            from_exponent(format!("{x:.precision$e}"))
        }
        _ => {
            let precision = ndigits.max(0) as usize;
            let text = format!("{x:.precision$}");
            let (whole, fraction) = text.split_once('.').unwrap_or((&text, ""));
            let all: String = format!("{whole}{fraction}");
            let trimmed = all.trim_start_matches('0');
            if trimmed.is_empty() {
                return (String::new(), -ndigits);
            }
            let leading = all.len() - trimmed.len();
            let decpt = whole.len() as i32 - leading as i32;
            let digits = trimmed.trim_end_matches('0').to_owned();
            (digits, decpt)
        }
    }
}

/// CPython's `format_float_short`.
fn format_float_short(
    d: f64,
    code: u8,
    mode: c_int,
    precision: i32,
    flags: c_int,
    upper: bool,
) -> (String, c_int) {
    let mut out = String::new();
    let mut negative = d.is_sign_negative();
    if d.is_nan() || d.is_infinite() {
        if d.is_nan() {
            negative = false;
        }
        if negative {
            out.push('-');
        } else if flags & DTSF_SIGN != 0 {
            out.push('+');
        }
        let (word, kind) = if d.is_nan() {
            ("nan", DTST_NAN)
        } else {
            ("inf", DTST_INFINITE)
        };
        out.push_str(&if upper {
            word.to_ascii_uppercase()
        } else {
            word.to_owned()
        });
        return (out, kind);
    }
    let (digits, decpt) = dtoa(d, mode, precision);
    let digits_len = digits.len() as i64;
    let mut decpt = i64::from(decpt);
    if flags & DTSF_NO_NEG_0 != 0 && negative && (digits.is_empty() || digits == "0") {
        negative = false;
    }
    let add_dot_0 = flags & DTSF_ADD_DOT_0 != 0;
    let alt = flags & DTSF_ALT != 0;
    let precision = i64::from(precision);
    let mut vdigits_end = digits_len;
    let mut use_exp = false;
    match code {
        b'e' => {
            use_exp = true;
            vdigits_end = precision;
        }
        b'f' => vdigits_end = decpt + precision,
        b'g' => {
            if decpt <= -4 || decpt > (if add_dot_0 { precision - 1 } else { precision }) {
                use_exp = true;
            }
            if alt {
                vdigits_end = precision;
            }
        }
        _ => {
            if decpt <= -4 || decpt > 16 {
                use_exp = true;
            }
        }
    }
    let mut exp = 0;
    if use_exp {
        exp = decpt - 1;
        decpt = 1;
    }
    let vdigits_start = if decpt <= 0 { decpt - 1 } else { 0 };
    vdigits_end = if !use_exp && add_dot_0 {
        vdigits_end.max(decpt + 1)
    } else {
        vdigits_end.max(decpt)
    };
    if negative {
        out.push('-');
    } else if flags & DTSF_SIGN != 0 {
        out.push('+');
    }
    let zeros = |out: &mut String, n: i64| {
        for _ in 0..n.max(0) {
            out.push('0');
        }
    };
    if decpt <= 0 {
        zeros(&mut out, decpt - vdigits_start);
        out.push('.');
        zeros(&mut out, -decpt);
    } else {
        zeros(&mut out, -vdigits_start);
    }
    if 0 < decpt && decpt <= digits_len {
        out.push_str(&digits[..decpt as usize]);
        out.push('.');
        out.push_str(&digits[decpt as usize..]);
    } else {
        out.push_str(&digits);
    }
    if digits_len < decpt {
        zeros(&mut out, decpt - digits_len);
        out.push('.');
        zeros(&mut out, vdigits_end - decpt);
    } else {
        zeros(&mut out, vdigits_end - digits_len);
    }
    if out.ends_with('.') && !alt {
        out.pop();
    }
    if use_exp {
        out.push(if upper { 'E' } else { 'e' });
        out.push(if exp < 0 { '-' } else { '+' });
        let _ = write!(out, "{:02}", exp.abs());
    }
    (out, DTST_FINITE)
}

/// `PyOS_double_to_string`: formats `val` (`'e' 'f' 'g' 'r'` and upper-case forms) into a
/// `PyMem_Malloc` buffer; null with an exception on a bad code or precision.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyOS_double_to_string(
    val: f64,
    format_code: c_char,
    precision: c_int,
    flags: c_int,
    kind: *mut c_int,
) -> *mut c_char {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    const PRECISION_MAX: c_int = 100;
    if !(-PRECISION_MAX..=PRECISION_MAX).contains(&precision) {
        raise_for_c(rt, Exc::ValueError, "precision too big");
        return null_mut();
    }
    let code = format_code as u8;
    let upper = matches!(code, b'E'..=b'G');
    let (code, mode, precision) = match code {
        b'e' | b'E' => (b'e', 2, precision + 1),
        b'f' | b'F' => (b'f', 3, precision),
        b'g' | b'G' => (b'g', 2, if precision == 0 { 1 } else { precision }),
        b'r' => {
            if precision != 0 {
                bad_internal(rt, "Python/pystrtod.c:1292");
                return null_mut();
            }
            (b'r', 0, 0)
        }
        _ => {
            bad_internal(rt, "Python/pystrtod.c:1298");
            return null_mut();
        }
    };
    let (text, result_kind) = format_float_short(val, code, mode, precision, flags, upper);
    if !kind.is_null() {
        // SAFETY: a valid out pointer (caller contract).
        unsafe { *kind = result_kind };
    }
    // SAFETY: plain allocation; `PyMem_Free` is the system `free` (contract §11).
    let buffer = unsafe { libc::malloc(text.len() + 1) }.cast::<u8>();
    if buffer.is_null() {
        raise_for_c(rt, Exc::MemoryError, objects::ErrArg::Empty);
        return null_mut();
    }
    // SAFETY: the buffer holds the text and its NUL.
    unsafe {
        core::ptr::copy_nonoverlapping(text.as_ptr(), buffer, text.len());
        *buffer.add(text.len()) = 0;
    }
    buffer.cast()
}
