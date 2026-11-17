//! The `PyNumber_*` protocol with CPython's dispatch and messages.
//!
//! Binary and in-place operators, ternary power, unary operators, `__index__` and the
//! int/float conversions; the dispatch itself is x2's operator protocol (`objects::number`).

use core::ffi::c_int;
use core::ptr::null_mut;

use abi::Value;
use objects::{
    BinOp, BuiltinType, Exc, Gc, PyResult, Rt, Slot, Type, UnaryOp, call, int, mro, number, numeric,
};

use crate::ffi::PyObject;
use crate::long::{is_int, raise_class_for_c, raise_for_c};
use crate::mirror;

/// CPython's `null_error`.
fn null_error(rt: &mut Rt) -> *mut PyObject {
    if !rt.is_pending() {
        raise_for_c(rt, Exc::SystemError, "null argument to internal routine");
    }
    null_mut()
}

/// Applies `f` to the values of two operands and returns a new reference.
///
/// # Safety
/// Exported-function contract; operands null or valid.
unsafe fn binary(
    a: *mut PyObject,
    b: *mut PyObject,
    f: impl FnOnce(&mut Rt, Value, Value) -> PyResult<Value>,
) -> *mut PyObject {
    // SAFETY: exported-function contract (interpreter thread, after init).
    let rt = unsafe { crate::rt() };
    if a.is_null() || b.is_null() {
        return null_error(rt);
    }
    // SAFETY: valid objects.
    let operands = unsafe { mirror::value(rt, a) }.and_then(|a| {
        // SAFETY: as above.
        let b = unsafe { mirror::value(rt, b) }?;
        Ok((a, b))
    });
    let result = operands.and_then(|(a, b)| f(rt, a, b));
    // SAFETY: as above.
    unsafe { mirror::ret(rt, result) }
}

/// Applies `f` to the value of one operand and returns a new reference.
///
/// # Safety
/// Exported-function contract; operand null or valid.
unsafe fn unary(
    a: *mut PyObject,
    f: impl FnOnce(&mut Rt, Value) -> PyResult<Value>,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if a.is_null() {
        return null_error(rt);
    }
    // SAFETY: valid object.
    let result = unsafe { mirror::value(rt, a) }.and_then(|a| f(rt, a));
    // SAFETY: as above.
    unsafe { mirror::ret(rt, result) }
}

macro_rules! binary_ops {
    ($($(#[$doc:meta])* $name:ident => $function:ident($op:expr);)*) => {
        $(
            $(#[$doc])*
            ///
            /// # Safety
            /// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn $name(a: *mut PyObject, b: *mut PyObject) -> *mut PyObject {
                // SAFETY: forwarded exported-function contract.
                unsafe { binary(a, b, |rt, a, b| number::$function(rt, $op, a, b)) }
            }
        )*
    };
}

binary_ops! {
    /// `PyNumber_Add`: `a + b`.
    PyNumber_Add => binary_op(BinOp::Add);
    /// `PyNumber_Subtract`: `a - b`.
    PyNumber_Subtract => binary_op(BinOp::Sub);
    /// `PyNumber_Multiply`: `a * b`.
    PyNumber_Multiply => binary_op(BinOp::Mul);
    /// `PyNumber_MatrixMultiply`: `a @ b`.
    PyNumber_MatrixMultiply => binary_op(BinOp::MatMul);
    /// `PyNumber_FloorDivide`: `a // b`.
    PyNumber_FloorDivide => binary_op(BinOp::FloorDiv);
    /// `PyNumber_TrueDivide`: `a / b`.
    PyNumber_TrueDivide => binary_op(BinOp::TrueDiv);
    /// `PyNumber_Remainder`: `a % b`.
    PyNumber_Remainder => binary_op(BinOp::Mod);
    /// `PyNumber_Divmod`: `divmod(a, b)`.
    PyNumber_Divmod => binary_op(BinOp::DivMod);
    /// `PyNumber_Lshift`: `a << b`.
    PyNumber_Lshift => binary_op(BinOp::LShift);
    /// `PyNumber_Rshift`: `a >> b`.
    PyNumber_Rshift => binary_op(BinOp::RShift);
    /// `PyNumber_And`: `a & b`.
    PyNumber_And => binary_op(BinOp::And);
    /// `PyNumber_Xor`: `a ^ b`.
    PyNumber_Xor => binary_op(BinOp::Xor);
    /// `PyNumber_Or`: `a | b`.
    PyNumber_Or => binary_op(BinOp::Or);
    /// `PyNumber_InPlaceAdd`: `a += b` (the value to store back).
    PyNumber_InPlaceAdd => inplace_op(BinOp::Add);
    /// `PyNumber_InPlaceSubtract`: `a -= b`.
    PyNumber_InPlaceSubtract => inplace_op(BinOp::Sub);
    /// `PyNumber_InPlaceMultiply`: `a *= b`.
    PyNumber_InPlaceMultiply => inplace_op(BinOp::Mul);
    /// `PyNumber_InPlaceMatrixMultiply`: `a @= b`.
    PyNumber_InPlaceMatrixMultiply => inplace_op(BinOp::MatMul);
    /// `PyNumber_InPlaceFloorDivide`: `a //= b`.
    PyNumber_InPlaceFloorDivide => inplace_op(BinOp::FloorDiv);
    /// `PyNumber_InPlaceTrueDivide`: `a /= b`.
    PyNumber_InPlaceTrueDivide => inplace_op(BinOp::TrueDiv);
    /// `PyNumber_InPlaceRemainder`: `a %= b`.
    PyNumber_InPlaceRemainder => inplace_op(BinOp::Mod);
    /// `PyNumber_InPlaceLshift`: `a <<= b`.
    PyNumber_InPlaceLshift => inplace_op(BinOp::LShift);
    /// `PyNumber_InPlaceRshift`: `a >>= b`.
    PyNumber_InPlaceRshift => inplace_op(BinOp::RShift);
    /// `PyNumber_InPlaceAnd`: `a &= b`.
    PyNumber_InPlaceAnd => inplace_op(BinOp::And);
    /// `PyNumber_InPlaceXor`: `a ^= b`.
    PyNumber_InPlaceXor => inplace_op(BinOp::Xor);
    /// `PyNumber_InPlaceOr`: `a |= b`.
    PyNumber_InPlaceOr => inplace_op(BinOp::Or);
}

/// The modulus argument: a null pointer counts as `None`.
///
/// # Safety
/// `op` null or valid.
unsafe fn modulus(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    if op.is_null() {
        return Ok(Value::NONE);
    }
    // SAFETY: valid object.
    unsafe { mirror::value(rt, op) }
}

/// `PyNumber_Power`: `pow(a, b, c)` (`c` = `None` for the two-argument form).
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyNumber_Power(
    a: *mut PyObject,
    b: *mut PyObject,
    c: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded exported-function contract.
    unsafe {
        binary(a, b, |rt, a, b| {
            let c = modulus(rt, c)?;
            number::power(rt, a, b, c)
        })
    }
}

/// `a **= b` with a modulus: `a.__ipow__(b, c)`, then the ternary protocol, with the `**=`
/// message when every candidate declines.
fn inplace_power(rt: &mut Rt, a: Value, b: Value, c: Value) -> PyResult<Value> {
    if c.is_none() {
        return number::inplace_op(rt, BinOp::Pow, a, b);
    }
    if number::is_exact_number(a) && number::is_exact_number(b) && number::is_exact_number(c) {
        return numeric::pow_mod(rt, a, b, c);
    }
    let mut after = None;
    while let Some(step) =
        number::operand_call(rt, BinOp::Pow, number::OperatorForm::InPlace, a, b, after)
    {
        let result = call::call_method_value(
            rt,
            step.method,
            step.receiver,
            &[step.other, c],
            Value::NONE,
        )?;
        if !result.is_not_implemented() {
            return Ok(result);
        }
        after = Some(step.stage);
    }
    let names = (rt.type_name(a), rt.type_name(b), rt.type_name(c));
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "unsupported operand type(s) for **=: '{}', '{}', '{}'",
            names.0, names.1, names.2
        ),
    ))
}

/// `PyNumber_InPlacePower`: `a **= b` (three-argument form with a modulus `c`).
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyNumber_InPlacePower(
    a: *mut PyObject,
    b: *mut PyObject,
    c: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded exported-function contract.
    unsafe {
        binary(a, b, |rt, a, b| {
            let c = modulus(rt, c)?;
            inplace_power(rt, a, b, c)
        })
    }
}

/// `PyNumber_Negative`: `-a`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyNumber_Negative(a: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded.
    unsafe { unary(a, |rt, a| number::unary_op(rt, UnaryOp::Neg, a)) }
}

/// `PyNumber_Positive`: `+a`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyNumber_Positive(a: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded.
    unsafe { unary(a, |rt, a| number::unary_op(rt, UnaryOp::Pos, a)) }
}

/// `PyNumber_Absolute`: `abs(a)`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyNumber_Absolute(a: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded.
    unsafe { unary(a, |rt, a| number::unary_op(rt, UnaryOp::Abs, a)) }
}

/// `PyNumber_Invert`: `~a`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyNumber_Invert(a: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded.
    unsafe { unary(a, |rt, a| number::unary_op(rt, UnaryOp::Invert, a)) }
}

/// `PyNumber_Index`: `operator.index(a)` as an exact int.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyNumber_Index(a: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded.
    unsafe { unary(a, number::index) }
}

/// Calls the builtin type `ty` with one argument.
fn call_type(rt: &mut Rt, ty: BuiltinType, value: Value) -> PyResult<Value> {
    let callable = rt.ty(ty).value(rt);
    call::call(rt, callable, &[value], Value::NONE)
}

/// `PyNumber_Long`: `int(a)` (text and buffers parsed in base 10).
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyNumber_Long(a: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded.
    unsafe {
        unary(a, |rt, a| {
            if a.is_int() || a.is_bigint() {
                return int::to_exact(rt, a);
            }
            call_type(rt, BuiltinType::Int, a)
        })
    }
}

/// `PyNumber_Float`: `float(a)`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyNumber_Float(a: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded.
    unsafe {
        unary(a, |rt, a| {
            if a.is_float() {
                return Ok(a);
            }
            call_type(rt, BuiltinType::Float, a)
        })
    }
}

/// `PyNumber_ToBase`: `bin`/`oct`/`str`/`hex` of `operator.index(n)` for base 2, 8, 10, 16.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyNumber_ToBase(n: *mut PyObject, base: c_int) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if !matches!(base, 2 | 8 | 10 | 16) {
        raise_for_c(
            rt,
            Exc::SystemError,
            "PyNumber_ToBase: base must be 2, 8, 10 or 16",
        );
        return null_mut();
    }
    // SAFETY: forwarded.
    unsafe {
        unary(n, |rt, n| {
            let exact = number::index(rt, n)?;
            if base == 10 {
                return int::repr(rt, exact);
            }
            let prefix = match base {
                2 => "0b",
                8 => "0o",
                _ => "0x",
            };
            let sign = if int::is_negative(exact) { "-" } else { "" };
            let digits = int::radix_text(exact, base as u32);
            objects::string::from_str(rt, &format!("{sign}{prefix}{digits}"))
        })
    }
}

/// `PyNumber_AsSsize_t`: `operator.index(a)` as a `Py_ssize_t`; out of range, raises `exc`
/// ("cannot fit 'T' into an index-sized integer") or clamps when `exc` is null.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyNumber_AsSsize_t(a: *mut PyObject, exc: *mut PyObject) -> isize {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if a.is_null() {
        null_error(rt);
        return -1;
    }
    // SAFETY: valid object.
    let Ok(value) = (unsafe { mirror::value(rt, a) }) else {
        return -1;
    };
    let Ok(exact) = number::index(rt, value) else {
        return -1;
    };
    if let Some(fits) = int::to_i64(exact) {
        return fits as isize;
    }
    if exc.is_null() {
        return if int::is_negative(exact) {
            isize::MIN
        } else {
            isize::MAX
        };
    }
    let message = format!(
        "cannot fit '{}' into an index-sized integer",
        rt.type_name(value)
    );
    // SAFETY: a valid exception class (caller contract).
    match unsafe { mirror::value(rt, exc) }
        .ok()
        .and_then(Gc::<Type>::downcast)
    {
        Some(class) => {
            raise_class_for_c(rt, class, message);
        }
        None => {
            raise_for_c(rt, Exc::SystemError, "exception is not a class");
        }
    }
    -1
}

/// `PyNumber_Check`: 1 if `a` has `__index__`, `__int__` or `__float__`, or is a complex.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyNumber_Check(a: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object (caller contract).
    let Ok(value) = (unsafe { mirror::value(rt, a) }) else {
        rt.clear_exception();
        return 0;
    };
    if number::is_exact_number(value) {
        return 1;
    }
    let ty = rt.type_of(value);
    c_int::from(
        ty.slot(Slot::Index).is_some()
            || ty.slot(Slot::Int).is_some()
            || ty.slot(Slot::Float).is_some()
            || mro::is_subtype(ty, rt.ty(BuiltinType::Complex)),
    )
}

/// `PyIndex_Check`: 1 if `a` has `__index__`.
///
/// # Safety
/// C callers pass valid object pointers (null only where CPython accepts it) and call on the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyIndex_Check(a: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object (caller contract).
    let Ok(value) = (unsafe { mirror::value(rt, a) }) else {
        rt.clear_exception();
        return 0;
    };
    if is_int(rt, value) {
        return 1;
    }
    c_int::from(rt.type_of(value).slot(Slot::Index).is_some())
}
