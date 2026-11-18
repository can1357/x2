//! `PyLong_*`: conversions between x2 ints (47-bit immediates and big ints) and C integers,
//! native byte buffers, digit export/import, strings, and the `Long` mirror kind.
//!
//! A `PyLongObject` mirror keeps CPython's size; its digits are private. For values whose
//! magnitude fits one 30-bit digit (CPython's "compact" ints) the mirror's `lv_tag` and first
//! digit are filled as CPython would, so code that peeks still sees the right value; every
//! exported function reads the x2 value instead. `PyLong_GetNativeLayout` describes the
//! export format: 30-bit digits in 32-bit words, least significant first, native endian.
//! Error messages, including CPython's `file:line` texts for NULL arguments, are the 3.15.2
//! interpreter's.

use core::ffi::{CStr, c_char, c_int, c_long, c_longlong, c_ulong, c_ulonglong, c_void};
use core::ptr::{self, null_mut};

use abi::Value;
use num_bigint::{BigInt as Integer, BigUint, Sign};
use objects::{ErrArg, Exc, Gc, PyResult, Rt, TypeFlags, attribute, int, intern, number};

use crate::ffi::{PyObject, PyTypeObject};
use crate::mirror::{self, KindOps, MirrorKind};
use crate::statics::StaticLong;

/// Bits per exported digit.
const SHIFT: u32 = 30;
/// Mask of one exported digit.
const MASK: u32 = (1 << SHIFT) - 1;
/// Largest magnitude of a compact int.
const COMPACT_MAX: i64 = MASK as i64;

/// Raises `exc` for a C caller: the exception stays pending and the caller reports it through
/// its error return value (CPython's `PyErr_SetString` followed by `return -1`).
pub(crate) fn raise_for_c(rt: &mut Rt, exc: Exc, arg: impl Into<ErrArg>) {
    // The token only marks the pending exception; C learns of it from the error return.
    let _ = rt.raise(exc, arg);
}

/// [`raise_for_c`] with any exception class (`overflow_exception`-style arguments).
pub(crate) fn raise_class_for_c(rt: &mut Rt, class: Gc<objects::Type>, arg: impl Into<ErrArg>) {
    // As in `raise_for_c`: the error return carries the failure to C.
    let _ = rt.raise_class(class, arg);
}

/// Raises CPython's `PyErr_BadInternalCall` text for the call site `site`.
pub(crate) fn bad_internal(rt: &mut Rt, site: &str) {
    raise_for_c(
        rt,
        Exc::SystemError,
        format_args!("{site}: bad argument to internal function"),
    );
}

/// `PyLong_Check`: an int, a bool or an int subclass instance.
pub(crate) fn is_int(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool() || rt.has_type_flags(value, TypeFlags::INT_SUBCLASS)
}

/// The value of a non-null argument.
///
/// # Safety
/// `op` is a valid object.
unsafe fn arg(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    // SAFETY: caller contract.
    unsafe { mirror::value(rt, op) }
}

/// The int itself, or the result of `__index__` (`_PyNumber_Index`).
fn int_or_index(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if is_int(rt, value) {
        Ok(value)
    } else {
        number::index(rt, value)
    }
}

/// The value as an i128 when it fits.
fn to_i128(value: Value) -> Option<i128> {
    if let Some(small) = int::to_i64(value) {
        return Some(i128::from(small));
    }
    int::with_big(value, |big| i128::try_from(big).ok())
}

/// The low 64 bits of the two's complement of `big`.
fn low_u64(big: &Integer) -> u64 {
    let bytes = big.to_signed_bytes_le();
    let mut word = if big.sign() == Sign::Minus {
        [0xff; 8]
    } else {
        [0; 8]
    };
    for (slot, byte) in word.iter_mut().zip(bytes) {
        *slot = byte;
    }
    u64::from_le_bytes(word)
}

/// The low 64 bits of the two's complement of an int value.
fn wrap_u64(value: Value) -> u64 {
    match int::to_i64(value) {
        Some(small) => small as u64,
        None => int::with_big(value, low_u64),
    }
}

/// The compact value (|v| < 2**30) of an int, if it is compact.
fn compact_value(value: Value) -> Option<i64> {
    int::to_i64(value).filter(|v| v.unsigned_abs() <= COMPACT_MAX as u64)
}

/// The number of bits of the absolute value.
fn num_bits(value: Value) -> u64 {
    match int::to_i64(value) {
        Some(small) => u64::from(64 - small.unsigned_abs().leading_zeros()),
        None => int::with_big(value, Integer::bits),
    }
}

/// -1, 0 or 1.
fn sign_of(value: Value) -> c_int {
    match int::to_i64(value) {
        Some(small) => small.signum() as c_int,
        None => int::with_big(value, |big| match big.sign() {
            Sign::Minus => -1,
            Sign::NoSign => 0,
            Sign::Plus => 1,
        }),
    }
}

/// New reference to an int built from `value`.
///
/// # Safety
/// After init, on the interpreter thread.
unsafe fn new_int(rt: &mut Rt, value: i128) -> *mut PyObject {
    if let Some(small) = i64::try_from(value).ok().and_then(Value::int) {
        // SAFETY: forwarded caller contract; an immediate int.
        return unsafe { mirror::fresh_immediate(rt, small) };
    }
    let result = int::from_i128(rt, value);
    // SAFETY: forwarded caller contract.
    unsafe { mirror::ret_fresh(rt, result) }
}

/// New reference to an int built from a big integer.
///
/// # Safety
/// After init, on the interpreter thread.
unsafe fn new_big(rt: &mut Rt, value: Integer) -> *mut PyObject {
    let result = int::from_big(rt, value);
    // SAFETY: forwarded caller contract.
    unsafe { mirror::ret(rt, result) }
}

// -------------------------------------------------------------------------------------------
// The Long mirror kind.

/// `max(sizeof(PyLongObject), tp_basicsize)` of the value's C type.
fn long_size(rt: &Rt, value: Value) -> usize {
    if !value.is_heap() {
        // An exact int (or bool): `PyLong_Type`'s struct, which the kind struct covers.
        return size_of::<StaticLong>();
    }
    kind_size(rt, value, size_of::<StaticLong>())
}

/// The size of a mirror of `value` whose kind struct has `base` bytes: larger when the
/// value's type is a C type with a larger `tp_basicsize`.
pub(crate) fn kind_size(rt: &Rt, value: Value, base: usize) -> usize {
    let ty = rt.type_of(value);
    let tp = match ty.builtin.get() {
        Some(builtin) => crate::types::builtin::static_type(builtin).cast::<PyObject>(),
        // SAFETY: bindings are read on the interpreter thread after init.
        None => match unsafe { mirror::lookup(ty.value(rt)) } {
            Some(tp) => tp,
            None => return base,
        },
    };
    // SAFETY: a bound type's C object is a valid type object.
    let basic = unsafe { (*tp.cast::<PyTypeObject>()).tp_basicsize };
    usize::try_from(basic).map_or(base, |basic| basic.max(base))
}

/// Fills CPython's tag and digit for compact values.
#[expect(
    clippy::unnecessary_wraps,
    reason = "the `KindOps::init` signature is fallible"
)]
unsafe fn long_init(_rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    let object = op.cast::<StaticLong>();
    let (tag, digit) = match compact_value(value) {
        Some(0) => (1, 0),
        Some(v) if v > 0 => (1 << 3, v as u32),
        Some(v) => ((1 << 3) | 2, v.unsigned_abs() as u32),
        // Two or more digits: only the count and sign matter to inline readers.
        None => {
            let digits = num_bits(value).div_ceil(u64::from(SHIFT)) as usize;
            (digits << 3 | if sign_of(value) < 0 { 2 } else { 0 }, 0)
        }
    };
    // SAFETY: a Long mirror is at least a `PyLongObject` (the kind size).
    unsafe {
        (*object).lv_tag = tag;
        (*object).ob_digit = digit;
    }
    Ok(())
}

/// Binds a C-primary int object (a C subtype instance allocated by `tp_alloc`) from the
/// compact tag and digit C code may have written.
unsafe fn long_bind(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    let object = op.cast::<StaticLong>();
    // SAFETY: a Long object is at least a `PyLongObject`.
    let (tag, digit, tp) = unsafe { ((*object).lv_tag, (*object).ob_digit, (*op).ob_type) };
    if tag >> 3 > 1 {
        return Err(rt.raise(
            Exc::SystemError,
            "a C int object with more than one digit cannot cross into Python",
        ));
    }
    let magnitude = i64::from(digit & MASK);
    let value = if tag & 3 == 2 { -magnitude } else { magnitude };
    let value = int::from_i64(rt, value)?;
    // SAFETY: the object's type pointer is valid.
    match unsafe { mirror::type_of_c(tp) } {
        Some(ty) => int::subclass(rt, ty, value),
        None => Ok(value),
    }
}

static LONG_OPS: KindOps = KindOps {
    size: long_size,
    init: long_init,
    bind: Some(long_bind),
    refresh: None,
    clear: None,
    live_size: None,
    set_live_size: None,
};

/// Registers the `Long` kind.
pub(crate) fn init() {
    // SAFETY: called once from `crate::init` on the interpreter thread.
    unsafe { mirror::register_kind(MirrorKind::Long, &LONG_OPS) };
}

// -------------------------------------------------------------------------------------------
// From C integers.

/// `PyLong_FromLong`: new int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FromLong(value: c_long) -> *mut PyObject {
    // SAFETY: exported-function contract (interpreter thread, after init).
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { new_int(rt, i128::from(value)) }
}

/// `PyLong_FromUnsignedLong`: new int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FromUnsignedLong(value: c_ulong) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { new_int(rt, i128::from(value)) }
}

/// `PyLong_FromSize_t`: new int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FromSize_t(value: usize) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { new_int(rt, value as i128) }
}

/// `PyLong_FromSsize_t`: new int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FromSsize_t(value: isize) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { new_int(rt, value as i128) }
}

/// `PyLong_FromLongLong`: new int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FromLongLong(value: c_longlong) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { new_int(rt, i128::from(value)) }
}

/// `PyLong_FromUnsignedLongLong`: new int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FromUnsignedLongLong(value: c_ulonglong) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { new_int(rt, i128::from(value)) }
}

/// `PyLong_FromInt32`: new int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FromInt32(value: i32) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { new_int(rt, i128::from(value)) }
}

/// `PyLong_FromUInt32`: new int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FromUInt32(value: u32) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { new_int(rt, i128::from(value)) }
}

/// `PyLong_FromInt64`: new int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FromInt64(value: i64) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { new_int(rt, i128::from(value)) }
}

/// `PyLong_FromUInt64`: new int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FromUInt64(value: u64) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { new_int(rt, i128::from(value)) }
}

/// `PyLong_FromVoidPtr`: the address as a non-negative int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FromVoidPtr(pointer: *mut c_void) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { new_int(rt, pointer.expose_provenance() as i128) }
}

/// `PyLong_FromDouble`: the truncated value; `OverflowError` for infinities, `ValueError` for NaN.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FromDouble(value: f64) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = objects::float::to_int(rt, value);
    // SAFETY: as above.
    unsafe { mirror::ret(rt, result) }
}

// -------------------------------------------------------------------------------------------
// To C integers.

/// `PyLong_AsLongAndOverflow` on a value: `(result, overflow)`; errors from `__index__`.
fn as_i64_overflow(rt: &mut Rt, value: Value) -> PyResult<(i64, c_int)> {
    let value = int_or_index(rt, value)?;
    Ok(match int::to_i64(value) {
        Some(v) => (v, 0),
        None => (-1, sign_of(value)),
    })
}

/// `PyLong_AsLongAndOverflow`: the value, or -1 with `*overflow` = ±1 when it does not fit.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsLongAndOverflow(
    op: *mut PyObject,
    overflow: *mut c_int,
) -> c_long {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `overflow` is a valid out pointer (caller contract).
    unsafe { *overflow = 0 };
    if op.is_null() {
        bad_internal(rt, "Objects/longobject.c:604");
        return -1;
    }
    // SAFETY: valid object.
    let result = unsafe { arg(rt, op) }.and_then(|v| as_i64_overflow(rt, v));
    match result {
        Ok((v, flag)) => {
            // SAFETY: as above.
            unsafe { *overflow = flag };
            v
        }
        Err(_) => -1,
    }
}

/// `PyLong_AsLongLongAndOverflow`: as `PyLong_AsLongAndOverflow` for `long long`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsLongLongAndOverflow(
    op: *mut PyObject,
    overflow: *mut c_int,
) -> c_longlong {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid out pointer.
    unsafe { *overflow = 0 };
    if op.is_null() {
        bad_internal(rt, "Objects/longobject.c:1748");
        return -1;
    }
    // SAFETY: valid object.
    let result = unsafe { arg(rt, op) }.and_then(|v| as_i64_overflow(rt, v));
    match result {
        Ok((v, flag)) => {
            // SAFETY: as above.
            unsafe { *overflow = flag };
            v
        }
        Err(_) => -1,
    }
}

/// `PyLong_AsLong` with a site and an overflow message.
///
/// # Safety
/// Exported-function contract.
unsafe fn as_long_checked(
    rt: &mut Rt,
    op: *mut PyObject,
    site: &str,
    message: &'static str,
) -> i64 {
    if op.is_null() {
        bad_internal(rt, site);
        return -1;
    }
    // SAFETY: valid object.
    match unsafe { arg(rt, op) }.and_then(|v| as_i64_overflow(rt, v)) {
        Ok((v, 0)) => v,
        Ok(_) => {
            raise_for_c(rt, Exc::OverflowError, message);
            -1
        }
        Err(_) => -1,
    }
}

/// `PyLong_AsLong`: the value, or -1 with `OverflowError`/`TypeError`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsLong(op: *mut PyObject) -> c_long {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe {
        as_long_checked(
            rt,
            op,
            "Objects/longobject.c:604",
            "Python int too large to convert to C long",
        )
    }
}

/// `PyLong_AsLongLong`: the value, or -1 with `OverflowError`/`TypeError`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsLongLong(op: *mut PyObject) -> c_longlong {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe {
        as_long_checked(
            rt,
            op,
            "Objects/longobject.c:1591",
            "int too big to convert",
        )
    }
}

/// `PyLong_AsInt`: the value, or -1 with `OverflowError`/`TypeError`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsInt(op: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    const MESSAGE: &str = "Python int too large to convert to C int";
    // SAFETY: as above.
    let value = unsafe { as_long_checked(rt, op, "Objects/longobject.c:604", MESSAGE) };
    if value == -1 && rt.is_pending() {
        return -1;
    }
    if let Ok(v) = c_int::try_from(value) {
        v
    } else {
        raise_for_c(rt, Exc::OverflowError, MESSAGE);
        -1
    }
}

/// The value of an exact-int-only argument (`PyLong_AsSsize_t` and friends):
/// `TypeError("an integer is required")` for anything else.
///
/// # Safety
/// Exported-function contract; `op` is null or valid.
unsafe fn strict_int(rt: &mut Rt, op: *mut PyObject, site: &str) -> Option<Value> {
    if op.is_null() {
        bad_internal(rt, site);
        return None;
    }
    // SAFETY: valid object.
    let value = unsafe { arg(rt, op) }.ok()?;
    if !is_int(rt, value) {
        raise_for_c(rt, Exc::TypeError, "an integer is required");
        return None;
    }
    Some(value)
}

/// `PyLong_AsSsize_t`: the value of an int (no `__index__`), or -1 with an exception.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsSsize_t(op: *mut PyObject) -> isize {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    let Some(value) = (unsafe { strict_int(rt, op, "Objects/longobject.c:714") }) else {
        return -1;
    };
    if let Some(v) = int::to_i64(value) {
        v as isize
    } else {
        raise_for_c(
            rt,
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        );
        -1
    }
}

/// An unsigned conversion of an int (no `__index__`) with CPython's messages.
///
/// # Safety
/// Exported-function contract.
unsafe fn as_unsigned(
    rt: &mut Rt,
    op: *mut PyObject,
    site: &str,
    negative: &'static str,
    too_big: &'static str,
) -> u64 {
    // SAFETY: forwarded.
    let Some(value) = (unsafe { strict_int(rt, op, site) }) else {
        return u64::MAX;
    };
    if sign_of(value) < 0 {
        raise_for_c(rt, Exc::OverflowError, negative);
        return u64::MAX;
    }
    if let Some(v) = to_i128(value).and_then(|v| u64::try_from(v).ok()) {
        v
    } else {
        raise_for_c(rt, Exc::OverflowError, too_big);
        u64::MAX
    }
}

/// `PyLong_AsUnsignedLong`: the value of a non-negative int, or `(unsigned long)-1`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsUnsignedLong(op: *mut PyObject) -> c_ulong {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe {
        as_unsigned(
            rt,
            op,
            "Objects/longobject.c:763",
            "can't convert negative value to unsigned int",
            "Python int too large to convert to C unsigned long",
        )
    }
}

/// `PyLong_AsSize_t`: the value of a non-negative int, or `(size_t)-1`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsSize_t(op: *mut PyObject) -> usize {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe {
        as_unsigned(
            rt,
            op,
            "Objects/longobject.c:816",
            "can't convert negative value to size_t",
            "Python int too large to convert to C size_t",
        ) as usize
    }
}

/// `PyLong_AsUnsignedLongLong`: the value of a non-negative int, or `(unsigned long long)-1`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsUnsignedLongLong(op: *mut PyObject) -> c_ulonglong {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe {
        as_unsigned(
            rt,
            op,
            "Objects/longobject.c:1635",
            "can't convert negative int to unsigned",
            "int too big to convert",
        )
    }
}

/// A masked conversion: the low 64 bits of the two's complement, after `__index__`.
///
/// # Safety
/// Exported-function contract.
unsafe fn as_mask(rt: &mut Rt, op: *mut PyObject, site: &str) -> u64 {
    if op.is_null() {
        bad_internal(rt, site);
        return u64::MAX;
    }
    // SAFETY: valid object.
    match unsafe { arg(rt, op) }.and_then(|v| int_or_index(rt, v)) {
        Ok(value) => wrap_u64(value),
        Err(_) => u64::MAX,
    }
}

/// `PyLong_AsUnsignedLongMask`: the value modulo 2**64.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsUnsignedLongMask(op: *mut PyObject) -> c_ulong {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { as_mask(rt, op, "Objects/longobject.c:884") }
}

/// `PyLong_AsUnsignedLongLongMask`: the value modulo 2**64.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsUnsignedLongLongMask(op: *mut PyObject) -> c_ulonglong {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { as_mask(rt, op, "Objects/longobject.c:1709") }
}

/// `PyLong_AsDouble`: the correctly rounded value of an int (no `__index__`).
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsDouble(op: *mut PyObject) -> f64 {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    let Some(value) = (unsafe { strict_int(rt, op, "Objects/longobject.c:3573") }) else {
        return -1.0;
    };
    int::to_f64(rt, value).unwrap_or(-1.0)
}

/// `PyLong_AsVoidPtr`: the address an int holds (negative values through `PyLong_AsLong`).
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsVoidPtr(op: *mut PyObject) -> *mut c_void {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let value = if op.is_null() {
        None
    } else {
        // SAFETY: a valid object (CPython requires one).
        unsafe { arg(rt, op) }.ok()
    };
    let negative = value.is_some_and(|v| is_int(rt, v) && sign_of(v) < 0);
    let address = if negative {
        // SAFETY: forwarded.
        unsafe { PyLong_AsLong(op) as usize }
    } else {
        // SAFETY: forwarded.
        unsafe { PyLong_AsUnsignedLong(op) as usize }
    };
    if address == usize::MAX && rt.is_pending() {
        return null_mut();
    }
    ptr::with_exposed_provenance_mut(address)
}

/// A fixed-width signed conversion through `PyLong_AsNativeBytes` semantics.
///
/// # Safety
/// Exported-function contract; `out` is a valid pointer.
unsafe fn as_fixed_signed(rt: &mut Rt, op: *mut PyObject, bits: u32, name: &str) -> Option<i64> {
    if op.is_null() {
        bad_internal(rt, "Objects/longobject.c:1293");
        return None;
    }
    // SAFETY: valid object.
    let value = unsafe { arg(rt, op) }
        .and_then(|v| int_or_index(rt, v))
        .ok()?;
    let fits = to_i128(value)
        .filter(|&v| v >= -(1_i128 << (bits - 1)) && v < 1_i128 << (bits - 1))
        .map(|v| v as i64);
    if fits.is_none() {
        raise_for_c(
            rt,
            Exc::OverflowError,
            format_args!("Python int too large to convert to C {name}"),
        );
    }
    fits
}

/// A fixed-width unsigned conversion.
///
/// # Safety
/// Exported-function contract.
unsafe fn as_fixed_unsigned(rt: &mut Rt, op: *mut PyObject, bits: u32, name: &str) -> Option<u64> {
    if op.is_null() {
        bad_internal(rt, "Objects/longobject.c:1293");
        return None;
    }
    // SAFETY: valid object.
    let value = unsafe { arg(rt, op) }
        .and_then(|v| int_or_index(rt, v))
        .ok()?;
    if sign_of(value) < 0 {
        raise_for_c(rt, Exc::ValueError, "Cannot convert negative int");
        return None;
    }
    let fits = to_i128(value)
        .filter(|&v| v < 1_i128 << bits)
        .map(|v| v as u64);
    if fits.is_none() {
        raise_for_c(
            rt,
            Exc::OverflowError,
            format_args!("Python int too large to convert to C {name}"),
        );
    }
    fits
}

/// `PyLong_AsInt32`: stores the value; 0, or -1 with an exception.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsInt32(op: *mut PyObject, out: *mut i32) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above; `out` is valid.
    match unsafe { as_fixed_signed(rt, op, 32, "int32_t") } {
        Some(v) => {
            // SAFETY: a valid out pointer (caller contract).
            unsafe { *out = v as i32 };
            0
        }
        None => -1,
    }
}

/// `PyLong_AsInt64`: stores the value; 0, or -1 with an exception.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsInt64(op: *mut PyObject, out: *mut i64) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above; `out` is valid.
    match unsafe { as_fixed_signed(rt, op, 64, "int64_t") } {
        Some(v) => {
            // SAFETY: a valid out pointer (caller contract).
            unsafe { *out = v };
            0
        }
        None => -1,
    }
}

/// `PyLong_AsUInt32`: stores the value; 0, or -1 with an exception.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsUInt32(op: *mut PyObject, out: *mut u32) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above; `out` is valid.
    match unsafe { as_fixed_unsigned(rt, op, 32, "uint32_t") } {
        Some(v) => {
            // SAFETY: a valid out pointer (caller contract).
            unsafe { *out = v as u32 };
            0
        }
        None => -1,
    }
}

/// `PyLong_AsUInt64`: stores the value; 0, or -1 with an exception.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsUInt64(op: *mut PyObject, out: *mut u64) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above; `out` is valid.
    match unsafe { as_fixed_unsigned(rt, op, 64, "uint64_t") } {
        Some(v) => {
            // SAFETY: a valid out pointer (caller contract).
            unsafe { *out = v };
            0
        }
        None => -1,
    }
}

// -------------------------------------------------------------------------------------------
// Signs, sizes, compact values.

/// The value of an int argument, or `TypeError("<prefix> int, got T")`.
///
/// # Safety
/// Exported-function contract; `op` valid.
unsafe fn int_arg(rt: &mut Rt, op: *mut PyObject, prefix: &str) -> Option<Value> {
    // SAFETY: forwarded.
    let value = unsafe { arg(rt, op) }.ok()?;
    if is_int(rt, value) {
        return Some(value);
    }
    raise_for_c(
        rt,
        Exc::TypeError,
        format_args!("{prefix} int, got {}", rt.type_name(value)),
    );
    None
}

/// `PyLong_IsPositive`: 1 if > 0, 0 otherwise, -1 for a non-int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_IsPositive(op: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { int_arg(rt, op, "expected") }.map_or(-1, |v| c_int::from(sign_of(v) > 0))
}

/// `PyLong_IsNegative`: 1 if < 0, 0 otherwise, -1 for a non-int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_IsNegative(op: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { int_arg(rt, op, "expected") }.map_or(-1, |v| c_int::from(sign_of(v) < 0))
}

/// `PyLong_IsZero`: 1 if zero, 0 otherwise, -1 for a non-int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_IsZero(op: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { int_arg(rt, op, "expected") }.map_or(-1, |v| c_int::from(sign_of(v) == 0))
}

/// `PyLong_GetSign`: stores -1, 0 or 1; 0, or -1 for a non-int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_GetSign(op: *mut PyObject, sign: *mut c_int) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above; `sign` valid.
    match unsafe { int_arg(rt, op, "expect") } {
        Some(v) => {
            // SAFETY: a valid out pointer (caller contract).
            unsafe { *sign = sign_of(v) };
            0
        }
        None => -1,
    }
}

/// `_PyLong_Sign`: -1, 0 or 1 of an int (no checks).
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyLong_Sign(op: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid int (caller contract).
    unsafe { arg(rt, op) }.map_or(0, sign_of)
}

/// `_PyLong_NumBits`: bits of the absolute value.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyLong_NumBits(op: *mut PyObject) -> i64 {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid int (caller contract).
    unsafe { arg(rt, op) }.map_or(-1, |v| num_bits(v) as i64)
}

/// The value of an int object for the compact helpers (0 when it cannot be read).
///
/// # Safety
/// Exported-function contract; `op` a valid int object.
unsafe fn compact_of(op: *const PyObject) -> Option<i64> {
    // SAFETY: forwarded.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object.
    let value = unsafe { arg(rt, op.cast_mut()) }.ok()?;
    compact_value(value)
}

/// `_PyX2_LongIsCompact`: 1 when |value| < 2**30 (CPython's one-digit ints).
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyX2_LongIsCompact(op: *const PyObject) -> c_int {
    // SAFETY: exported-function contract.
    c_int::from(unsafe { compact_of(op) }.is_some())
}

/// `_PyX2_LongCompactValue`: the value of a compact int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyX2_LongCompactValue(op: *const PyObject) -> isize {
    // SAFETY: exported-function contract.
    unsafe { compact_of(op) }.unwrap_or(0) as isize
}

/// `PyUnstable_Long_IsCompact`: as `_PyX2_LongIsCompact`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnstable_Long_IsCompact(op: *const PyObject) -> c_int {
    // SAFETY: exported-function contract.
    c_int::from(unsafe { compact_of(op) }.is_some())
}

/// `PyUnstable_Long_CompactValue`: as `_PyX2_LongCompactValue`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnstable_Long_CompactValue(op: *const PyObject) -> isize {
    // SAFETY: exported-function contract.
    unsafe { compact_of(op) }.unwrap_or(0) as isize
}

/// `_PyLong_Copy`: a new exact int equal to `src`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyLong_Copy(src: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid int (caller contract).
    let result = unsafe { arg(rt, src) }.and_then(|v| int::to_exact(rt, v));
    // SAFETY: as above.
    unsafe { mirror::ret(rt, result) }
}

/// `_PyLong_GCD`: the non-negative greatest common divisor of two ints.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyLong_GCD(a: *mut PyObject, b: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid ints (caller contract).
    let Ok(a) = (unsafe { arg(rt, a) }) else {
        return null_mut();
    };
    // SAFETY: as above.
    let Ok(b) = (unsafe { arg(rt, b) }) else {
        return null_mut();
    };
    let (mut x, mut y) = (int::to_big(a), int::to_big(b));
    while y.sign() != Sign::NoSign {
        let remainder = &x % &y;
        x = y;
        y = remainder;
    }
    if x.sign() == Sign::Minus {
        x = -x;
    }
    // SAFETY: as above.
    unsafe { new_big(rt, x) }
}

// -------------------------------------------------------------------------------------------
// Native bytes.

/// CPython's `_resolve_endianness`: -1 or the native bit selects the host order.
const fn little_endian(flags: c_int) -> bool {
    if flags == -1 || flags & 2 != 0 {
        cfg!(target_endian = "little")
    } else {
        flags & 1 != 0
    }
}

/// Writes the low `n` bytes of `big`'s two's complement in the requested order and reports
/// whether the value fits (`signed`: as a signed number; else as an unsigned one).
fn write_bytes(big: &Integer, out: &mut [u8], little: bool, signed: bool) -> bool {
    let bytes = big.to_signed_bytes_le();
    let fill = if big.sign() == Sign::Minus { 0xff } else { 0 };
    for (index, slot) in out.iter_mut().enumerate() {
        *slot = bytes.get(index).copied().unwrap_or(fill);
    }
    if !little {
        out.reverse();
    }
    let n = out.len();
    if signed {
        bytes.len() <= n
    } else {
        let magnitude = big.magnitude().to_bytes_le();
        let used = if big.sign() == Sign::NoSign {
            0
        } else {
            magnitude.len()
        };
        used <= n
    }
}

/// `_fits_in_n_bits` of CPython's `PyLong_AsNativeBytes`.
const fn fits_in_bits(value: i64, bits: i64) -> bool {
    if bits >= 64 {
        return true;
    }
    let extended = value >> (bits - 1);
    extended == 0 || extended == -1
}

/// `PyLong_AsNativeBytes`: writes `n` bytes of the value; the bytes needed, or -1.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_AsNativeBytes(
    op: *mut PyObject,
    buffer: *mut c_void,
    n: isize,
    flags: c_int,
) -> isize {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if op.is_null() || n < 0 {
        bad_internal(rt, "Objects/longobject.c:1293");
        return -1;
    }
    let little = little_endian(flags);
    // SAFETY: valid object.
    let Ok(value) = (unsafe { arg(rt, op) }) else {
        return -1;
    };
    let value = if is_int(rt, value) {
        value
    } else if flags != -1 && flags & 16 != 0 {
        match number::index(rt, value) {
            Ok(v) => v,
            Err(_) => return -1,
        }
    } else {
        raise_for_c(
            rt,
            Exc::TypeError,
            format_args!("expect int, got {}", rt.type_name(value)),
        );
        return -1;
    };
    if flags != -1 && flags & 8 != 0 && sign_of(value) < 0 {
        raise_for_c(rt, Exc::ValueError, "Cannot convert negative int");
        return -1;
    }
    let unsigned_buffer = flags == -1 || flags & 4 != 0;
    let n_bytes = n as usize;
    let out: &mut [u8] = if n_bytes == 0 {
        &mut []
    } else {
        // SAFETY: the caller provides `n` writable bytes.
        unsafe { core::slice::from_raw_parts_mut(buffer.cast::<u8>(), n_bytes) }
    };
    if let Some(compact) = compact_value(value) {
        const WIDTH: isize = 8;
        if n == 0 {
            return WIDTH;
        }
        let big = Integer::from(compact);
        write_bytes(&big, out, little, true);
        if n > WIDTH {
            return WIDTH;
        }
        let bits = 8 * n as i64;
        if fits_in_bits(compact, bits) {
            return n;
        }
        if compact > 0 && fits_in_bits(compact, bits + 1) {
            return if unsigned_buffer { n } else { n + 1 };
        }
        return WIDTH;
    }
    let big = int::to_big(value);
    if n > 0 {
        write_bytes(&big, out, little, true);
    }
    let nb = big.bits();
    let mut result = (nb / 8) as isize + 1;
    if n > 0 && result == n + 1 && nb % 8 == 0 {
        let msb = if little { out[n_bytes - 1] } else { out[0] };
        if big.sign() == Sign::Minus {
            let rest_zero = if little {
                out[..n_bytes - 1].iter().all(|&b| b == 0)
            } else {
                out[1..].iter().all(|&b| b == 0)
            };
            if msb == 0x80 && rest_zero {
                result = n;
            }
        } else if msb & 0x80 != 0 {
            result = if unsigned_buffer { n } else { n + 1 };
        }
    }
    result
}

/// Builds an int from `n` bytes.
///
/// # Safety
/// `bytes` points to `n` readable bytes (or `n` is 0).
unsafe fn int_from_bytes(
    rt: &mut Rt,
    bytes: *const u8,
    n: usize,
    little: bool,
    signed: bool,
) -> *mut PyObject {
    if n == 0 {
        // SAFETY: exported-function contract.
        return unsafe { new_int(rt, 0) };
    }
    // SAFETY: caller contract.
    let slice = unsafe { core::slice::from_raw_parts(bytes, n) };
    let value = match (little, signed) {
        (true, true) => Integer::from_signed_bytes_le(slice),
        (false, true) => Integer::from_signed_bytes_be(slice),
        (true, false) => Integer::from_bytes_le(Sign::Plus, slice),
        (false, false) => Integer::from_bytes_be(Sign::Plus, slice),
    };
    // SAFETY: exported-function contract.
    unsafe { new_big(rt, value) }
}

/// `PyLong_FromNativeBytes`: an int from `n` bytes (signed unless the unsigned-buffer flag).
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FromNativeBytes(
    buffer: *const c_void,
    n: usize,
    flags: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if buffer.is_null() {
        bad_internal(rt, "Objects/longobject.c:1470");
        return null_mut();
    }
    let signed = flags == -1 || flags & 4 == 0;
    // SAFETY: `n` readable bytes (caller contract).
    unsafe { int_from_bytes(rt, buffer.cast(), n, little_endian(flags), signed) }
}

/// `PyLong_FromUnsignedNativeBytes`: a non-negative int from `n` bytes.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FromUnsignedNativeBytes(
    buffer: *const c_void,
    n: usize,
    flags: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if buffer.is_null() {
        bad_internal(rt, "Objects/longobject.c:1492");
        return null_mut();
    }
    // SAFETY: `n` readable bytes.
    unsafe { int_from_bytes(rt, buffer.cast(), n, little_endian(flags), false) }
}

/// `_PyLong_FromByteArray`: an int from `n` bytes in the given order and signedness.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyLong_FromByteArray(
    bytes: *const u8,
    n: usize,
    little_endian: c_int,
    is_signed: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `n` readable bytes.
    unsafe { int_from_bytes(rt, bytes, n, little_endian != 0, is_signed != 0) }
}

/// `_PyLong_AsByteArray`: the low `n` bytes of an int; 0, or -1 (with an exception when
/// `with_exceptions`) for a negative unsigned or a value that does not fit.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyLong_AsByteArray(
    op: *mut PyObject,
    bytes: *mut u8,
    n: usize,
    little_endian: c_int,
    is_signed: c_int,
    with_exceptions: c_int,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid int (caller contract).
    let Ok(value) = (unsafe { arg(rt, op) }) else {
        return -1;
    };
    let big = int::to_big(value);
    if is_signed == 0 && big.sign() == Sign::Minus {
        if with_exceptions != 0 {
            raise_for_c(
                rt,
                Exc::OverflowError,
                "can't convert negative int to unsigned",
            );
        }
        return -1;
    }
    let out: &mut [u8] = if n == 0 {
        &mut []
    } else {
        // SAFETY: `n` writable bytes (caller contract).
        unsafe { core::slice::from_raw_parts_mut(bytes, n) }
    };
    if write_bytes(&big, out, little_endian != 0, is_signed != 0) {
        return 0;
    }
    if with_exceptions != 0 {
        raise_for_c(rt, Exc::OverflowError, "int too big to convert");
    }
    -1
}

// -------------------------------------------------------------------------------------------
// Digit export and import.

/// `PyLongLayout`.
#[repr(C)]
pub struct PyLongLayout {
    /// Bits per digit.
    pub bits_per_digit: u8,
    /// Bytes per digit.
    pub digit_size: u8,
    /// -1: least significant digit first.
    pub digits_order: i8,
    /// -1: little endian digits.
    pub digit_endianness: i8,
}

static NATIVE_LAYOUT: PyLongLayout = PyLongLayout {
    bits_per_digit: SHIFT as u8,
    digit_size: 4,
    digits_order: -1,
    digit_endianness: if cfg!(target_endian = "little") {
        -1
    } else {
        1
    },
};

/// `PyLong_GetNativeLayout`: the digit layout of `PyLong_Export` and `PyLongWriter`.
#[unsafe(no_mangle)]
pub extern "C" fn PyLong_GetNativeLayout() -> *const PyLongLayout {
    &raw const NATIVE_LAYOUT
}

/// `PyLongExport`.
#[repr(C)]
pub struct PyLongExport {
    /// The value when it fits an `int64_t` (`digits` is null then).
    pub value: i64,
    /// 1 for a negative number with digits.
    pub negative: u8,
    /// Digit count.
    pub ndigits: isize,
    /// The 30-bit digits, least significant first.
    pub digits: *const c_void,
    /// C's `_reserved`: the digit buffer (`malloc`ed), freed by `PyLong_FreeExport`.
    pub reserved: usize,
}

/// The magnitude as 30-bit digits, least significant first (at least one digit).
fn to_digits(big: &Integer) -> Vec<u32> {
    let mut digits = Vec::new();
    let mut accumulator = 0_u64;
    let mut held = 0_u32;
    for word in big.magnitude().iter_u32_digits() {
        accumulator |= u64::from(word) << held;
        held += 32;
        while held >= SHIFT {
            digits.push((accumulator & u64::from(MASK)) as u32);
            accumulator >>= SHIFT;
            held -= SHIFT;
        }
    }
    if accumulator != 0 {
        digits.push(accumulator as u32);
    }
    while digits.len() > 1 && digits.last() == Some(&0) {
        digits.pop();
    }
    if digits.is_empty() {
        digits.push(0);
    }
    digits
}

/// The non-negative number with 30-bit `digits`, least significant first.
fn from_digits(digits: &[u32]) -> BigUint {
    let mut words = Vec::with_capacity(digits.len() * SHIFT as usize / 32 + 1);
    let mut accumulator = 0_u64;
    let mut held = 0_u32;
    for &digit in digits {
        accumulator |= u64::from(digit & MASK) << held;
        held += SHIFT;
        if held >= 32 {
            words.push(accumulator as u32);
            accumulator >>= 32;
            held -= 32;
        }
    }
    if held > 0 {
        words.push(accumulator as u32);
    }
    BigUint::new(words)
}

/// `PyLong_Export`: the value, or its digits when it does not fit `int64_t`; 0 or -1.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_Export(op: *mut PyObject, export: *mut PyLongExport) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `export` is valid (caller contract).
    let export = unsafe { &mut *export };
    export.value = 0;
    export.negative = 0;
    export.ndigits = 0;
    export.digits = ptr::null();
    export.reserved = 0;
    // SAFETY: valid object.
    let Some(value) = (unsafe { int_arg(rt, op, "expect") }) else {
        return -1;
    };
    if let Some(small) = int::to_i64(value) {
        export.value = small;
        return 0;
    }
    let big = int::to_big(value);
    let digits = to_digits(&big);
    // SAFETY: plain allocation of the digit array.
    let block = unsafe { libc::malloc(digits.len() * size_of::<u32>()) }.cast::<u32>();
    if block.is_null() {
        raise_for_c(rt, Exc::MemoryError, ErrArg::Empty);
        return -1;
    }
    // SAFETY: the block holds `digits.len()` digits.
    unsafe { ptr::copy_nonoverlapping(digits.as_ptr(), block, digits.len()) };
    export.negative = u8::from(big.sign() == Sign::Minus);
    export.ndigits = digits.len() as isize;
    export.digits = block.cast();
    export.reserved = block.expose_provenance();
    0
}

/// `PyLong_FreeExport`: releases the digits of `PyLong_Export`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FreeExport(export: *mut PyLongExport) {
    // SAFETY: `export` is valid (caller contract).
    let export = unsafe { &mut *export };
    if export.reserved != 0 {
        // SAFETY: the block was allocated by `PyLong_Export`.
        unsafe { libc::free(ptr::with_exposed_provenance_mut::<c_void>(export.reserved)) };
        export.reserved = 0;
    }
}

/// The writer block: sign, digit count, then the digits.
#[repr(C)]
struct Writer {
    negative: c_int,
    ndigits: isize,
}

/// `PyLongWriter_Create`: a writer for `ndigits` digits (stored through `*digits`).
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLongWriter_Create(
    negative: c_int,
    ndigits: isize,
    digits: *mut *mut c_void,
) -> *mut c_void {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if ndigits <= 0 {
        raise_for_c(rt, Exc::ValueError, "ndigits must be positive");
        return null_mut();
    }
    let Some(size) = (ndigits as usize)
        .checked_mul(size_of::<u32>())
        .and_then(|n| n.checked_add(size_of::<Writer>()))
    else {
        raise_for_c(rt, Exc::MemoryError, ErrArg::Empty);
        return null_mut();
    };
    // SAFETY: plain zeroed allocation.
    let block = unsafe { libc::calloc(1, size) }.cast::<Writer>();
    if block.is_null() {
        raise_for_c(rt, Exc::MemoryError, ErrArg::Empty);
        return null_mut();
    }
    // SAFETY: fresh block of `size` bytes; `digits` is a valid out pointer.
    unsafe {
        (*block).negative = negative;
        (*block).ndigits = ndigits;
        *digits = block.add(1).cast();
    }
    block.cast()
}

/// `PyLongWriter_Finish`: the int written; frees the writer.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLongWriter_Finish(writer: *mut c_void) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let block = writer.cast::<Writer>();
    // SAFETY: a block from `PyLongWriter_Create`.
    let (negative, digits) = unsafe {
        let count = (*block).ndigits as usize;
        let digits = core::slice::from_raw_parts(block.add(1).cast::<u32>(), count);
        ((*block).negative != 0, from_digits(digits))
    };
    // SAFETY: the writer is consumed.
    unsafe { libc::free(writer) };
    let sign = if negative { Sign::Minus } else { Sign::Plus };
    // SAFETY: exported-function contract.
    unsafe { new_big(rt, Integer::from_biguint(sign, digits)) }
}

/// `PyLongWriter_Discard`: frees a writer without building an int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLongWriter_Discard(writer: *mut c_void) {
    if !writer.is_null() {
        // SAFETY: a block from `PyLongWriter_Create`.
        unsafe { libc::free(writer) };
    }
}

/// `_PyLong_FromDigits`: an int from 30-bit digits (least significant first).
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyLong_FromDigits(
    negative: c_int,
    count: isize,
    digits: *const u32,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let slice: &[u32] = if count <= 0 || digits.is_null() {
        &[]
    } else {
        // SAFETY: `count` readable digits (caller contract).
        unsafe { core::slice::from_raw_parts(digits, count as usize) }
    };
    let sign = if negative != 0 {
        Sign::Minus
    } else {
        Sign::Plus
    };
    // SAFETY: as above.
    unsafe { new_big(rt, Integer::from_biguint(sign, from_digits(slice))) }
}

// -------------------------------------------------------------------------------------------
// Strings and info.

/// Base check of `PyLong_FromString`.
fn valid_base(base: c_int) -> bool {
    base == 0 || (2..=36).contains(&base)
}

/// `PyLong_FromString`: parses a NUL-terminated string; `*pend` is set to its end on success.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FromString(
    text: *const c_char,
    pend: *mut *mut c_char,
    base: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if !valid_base(base) {
        raise_for_c(rt, Exc::ValueError, "int() arg 2 must be >= 2 and <= 36");
        return null_mut();
    }
    // SAFETY: a NUL-terminated string (caller contract).
    let bytes = unsafe { CStr::from_ptr(text) }.to_bytes();
    // Non-ASCII bytes decode as U+FFFD (CPython's "replace"), which no number accepts.
    let points: Vec<u32> = bytes
        .iter()
        .map(|&b| if b < 0x80 { u32::from(b) } else { 0xfffd })
        .collect();
    let result = int::parse(rt, &points, base as u32).or_else(|raised| {
        // CPython shows the first 200 bytes of the text, decoded.
        let shown = String::from_utf8_lossy(&bytes[..bytes.len().min(200)]).into_owned();
        let shown = objects::string::from_str(rt, &shown)?;
        invalid_literal(rt, raised, shown, base)
    });
    if result.is_ok() && !pend.is_null() {
        // SAFETY: the end of the string the caller passed.
        unsafe { *pend = text.add(bytes.len()).cast_mut() };
    }
    // SAFETY: as above.
    unsafe { mirror::ret(rt, result) }
}

/// `PyLong_FromUnicodeObject`: parses a str (Unicode digits and spaces allowed).
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_FromUnicodeObject(op: *mut PyObject, base: c_int) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object.
    let Ok(value) = (unsafe { arg(rt, op) }) else {
        return null_mut();
    };
    let Some(text) = Gc::<objects::string::Str>::downcast(value) else {
        bad_internal(rt, "Objects/unicodeobject.c:9518");
        return null_mut();
    };
    if !valid_base(base) {
        raise_for_c(rt, Exc::ValueError, "int() arg 2 must be >= 2 and <= 36");
        return null_mut();
    }
    let points: Vec<u32> = (0..objects::string::len(text))
        .map(|index| objects::string::code_point_at(text, index))
        .collect();
    let result = int::parse(rt, &points, base as u32)
        .or_else(|raised| invalid_literal(rt, raised, value, base));
    // SAFETY: as above.
    unsafe { mirror::ret(rt, result) }
}

/// Replaces `int::parse`'s generic "invalid literal for `int()`" with CPython's
/// `"invalid literal for int() with base %d: %.200R"` of `shown`; other errors pass through.
fn invalid_literal(
    rt: &mut Rt,
    raised: objects::Raised,
    shown: Value,
    base: c_int,
) -> PyResult<Value> {
    if !(rt.pending_matches(Exc::ValueError)
        && matches!(
            rt.pending_arg(),
            ErrArg::Static("invalid literal for int()")
        ))
    {
        return Err(raised);
    }
    rt.clear_exception();
    let repr = objects::repr::repr(rt, shown)?;
    let repr = Gc::<objects::string::Str>::downcast(repr)
        .map_or_else(String::new, |text| text.to_string());
    let repr: String = repr.chars().take(200).collect();
    Err(rt.raise(
        Exc::ValueError,
        format!("invalid literal for int() with base {base}: {repr}"),
    ))
}

/// `sys.<name>` as a new reference.
///
/// # Safety
/// Exported-function contract.
pub(crate) unsafe fn sys_attribute(rt: &mut Rt, name: &'static str) -> *mut PyObject {
    let result = rt.import_module("sys").and_then(|sys| {
        let key = intern::intern_static(rt, name)?;
        attribute::getattr(rt, sys, key)
    });
    // SAFETY: forwarded.
    unsafe { mirror::ret(rt, result) }
}

/// `PyLong_GetInfo`: `sys.int_info`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyLong_GetInfo() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    unsafe { sys_attribute(rt, "int_info") }
}

// -------------------------------------------------------------------------------------------
// PyOS_strtoul / PyOS_strtol (Python/mystrtoul.c).

/// Sets the C `errno`.
pub(crate) fn set_errno(value: c_int) {
    // SAFETY: the thread-local errno location is always valid.
    unsafe {
        #[cfg(target_vendor = "apple")]
        {
            *libc::__error() = value;
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            *libc::__errno_location() = value;
        }
    }
}

/// The C `errno`.
pub(crate) fn errno() -> c_int {
    // SAFETY: the thread-local errno location is always valid.
    unsafe {
        #[cfg(target_vendor = "apple")]
        {
            *libc::__error()
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            *libc::__errno_location()
        }
    }
}

/// The digit value of an ASCII byte (37 for non-digits), as `_PyLong_DigitValue`.
const fn digit_value(byte: u8) -> u32 {
    match byte {
        b'0'..=b'9' => (byte - b'0') as u32,
        b'a'..=b'z' => (byte - b'a') as u32 + 10,
        b'A'..=b'Z' => (byte - b'A') as u32 + 10,
        _ => 37,
    }
}

/// `Py_ISSPACE`.
const fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
}

/// A port of CPython's `PyOS_strtoul`: `(value, end offset)`; `ERANGE` in `errno` on overflow.
fn strtoul(bytes: &[u8], base: c_int) -> (u64, usize) {
    let at = |i: usize| bytes.get(i).copied().unwrap_or(0);
    let mut i = 0;
    while is_space(at(i)) {
        i += 1;
    }
    let mut base = base as u32;
    // A prefix needs at least one digit after it; otherwise the scan stops at the letter.
    let prefixed = |i: &mut usize, letters: [u8; 2], radix: u32| -> Option<(u64, usize)> {
        if letters.contains(&at(*i)) {
            if digit_value(at(*i + 1)) >= radix {
                return Some((0, *i));
            }
            *i += 1;
        }
        None
    };
    match base {
        0 => {
            if at(i) == b'0' {
                i += 1;
                if matches!(at(i), b'x' | b'X') {
                    if let Some(early) = prefixed(&mut i, *b"xX", 16) {
                        return early;
                    }
                    base = 16;
                } else if matches!(at(i), b'o' | b'O') {
                    if let Some(early) = prefixed(&mut i, *b"oO", 8) {
                        return early;
                    }
                    base = 8;
                } else if matches!(at(i), b'b' | b'B') {
                    if let Some(early) = prefixed(&mut i, *b"bB", 2) {
                        return early;
                    }
                    base = 2;
                } else {
                    while at(i) == b'0' {
                        i += 1;
                    }
                    while is_space(at(i)) {
                        i += 1;
                    }
                    return (0, i);
                }
            } else {
                base = 10;
            }
        }
        16 | 8 | 2 if at(i) == b'0' => {
            i += 1;
            let letters = match base {
                16 => *b"xX",
                8 => *b"oO",
                _ => *b"bB",
            };
            if let Some(early) = prefixed(&mut i, letters, base) {
                return early;
            }
        }
        _ => {}
    }
    if !(2..=36).contains(&base) {
        return (0, i);
    }
    while at(i) == b'0' {
        i += 1;
    }
    let mut result = 0_u64;
    while digit_value(at(i)) < base {
        let digit = u64::from(digit_value(at(i)));
        let Some(next) = result
            .checked_mul(u64::from(base))
            .and_then(|r| r.checked_add(digit))
        else {
            while digit_value(at(i)) < base {
                i += 1;
            }
            set_errno(libc::ERANGE);
            return (u64::MAX, i);
        };
        result = next;
        i += 1;
    }
    (result, i)
}

/// `PyOS_strtoul`: an unsigned long from text (C semantics with Python's prefixes); `errno`
/// is `ERANGE` on overflow.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyOS_strtoul(
    text: *const c_char,
    end: *mut *mut c_char,
    base: c_int,
) -> c_ulong {
    // SAFETY: a NUL-terminated string (caller contract).
    let bytes = unsafe { CStr::from_ptr(text) }.to_bytes();
    let (value, offset) = strtoul(bytes, base);
    if !end.is_null() {
        // SAFETY: an offset inside the string.
        unsafe { *end = text.add(offset).cast_mut() };
    }
    value
}

/// `PyOS_strtol`: a signed long from text; `errno` is `ERANGE` (and the result `LONG_MAX`)
/// when the magnitude does not fit, whatever the sign, as CPython.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyOS_strtol(
    text: *const c_char,
    end: *mut *mut c_char,
    base: c_int,
) -> c_long {
    // SAFETY: a NUL-terminated string (caller contract).
    let bytes = unsafe { CStr::from_ptr(text) }.to_bytes();
    let mut start = 0;
    while bytes.get(start).copied().is_some_and(is_space) {
        start += 1;
    }
    let sign = bytes.get(start).copied();
    if matches!(sign, Some(b'-' | b'+')) {
        start += 1;
    }
    let (value, offset) = strtoul(&bytes[start..], base);
    if !end.is_null() {
        // SAFETY: an offset inside the string.
        unsafe { *end = text.add(start + offset).cast_mut() };
    }
    if i64::try_from(value).is_ok() {
        let result = value as i64;
        if sign == Some(b'-') {
            result.wrapping_neg()
        } else {
            result
        }
    } else if sign == Some(b'-') && value == 1 << 63 {
        i64::MIN
    } else {
        set_errno(libc::ERANGE);
        i64::MAX
    }
}
