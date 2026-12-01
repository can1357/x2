//! The arithmetic families (codegen.md §1.5.4; PLAN.md §2.6 "Hot-path shapes"): `<op>VV`,
//! `<op>VK`, `<op>KV`, `I<op>VV`, `I<op>VK` for the 13 binary operators.
//!
//! One generic body, [`arith`], serves all 65 opcodes: a [`Form`] says where the two operands
//! come from and whether the operation is in-place, the [`BinOp`] says which operator. Each
//! opcode's body is a one-line instantiation (see [`ADDVV`]); `WIDE` reuses the same
//! instantiation with wide operands. The fast paths need no switch at run time: `op` and the
//! form are constants after inlining.
//!
//! - INT×INT for `+`, `-`, `*`: `Value::int_add`/`int_sub`/`int_mul` (V4: the CPU overflow
//!   flag or `checked_mul`), falling to the slow path on overflow, never to float.
//! - FLOAT×FLOAT for `+`, `-`, `*`: IEEE arithmetic, NaN canonicalised by `Value::from_f64`.
//! - Everything else: [`binary`] (`number::binary_op`) or, for the in-place forms,
//!   [`inplace`] (`number::inplace_op`). In-place forms share the fast paths: ints and floats
//!   are immutable, so `x += y` on them is `x + y`.
//!
//! Immediate division, floor/modulo, shifts and bitwise operations stay inline when their
//! result is representable. Float floor/modulo and every power use the validated object
//! runtime; the handlers never maintain a second implementation of their corner cases.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use core::hint::{cold_path, likely};

use abi::{Ctl, St, Thread, Value};
use objects::number::{self, OperatorForm};
use objects::string::Str;
use objects::{BinOp, Gc, Rt, float, numeric, to_abi};

use crate::dunder::{self, Operator};
use crate::operand::Operands;
use crate::slow::{generic, slow};

/// Where an arithmetic instruction's two operands come from.
pub trait Form {
    /// True for the in-place forms (`__iop__` first).
    const INPLACE: bool;

    /// The left and right operands.
    ///
    /// # Safety
    /// `st` is a running handler's state and `o` its verified operands.
    unsafe fn operands(st: &St, o: impl Operands) -> (Value, Value);
}

/// `R[B] op R[C]`.
pub struct Vv;

impl Form for Vv {
    const INPLACE: bool = false;

    #[inline(always)]
    unsafe fn operands(st: &St, o: impl Operands) -> (Value, Value) {
        // SAFETY: B and C are registers of the running frame (H3).
        unsafe { (st.r(o.b()), st.r(o.c())) }
    }
}

/// `R[B] op K[C]`.
pub struct Vk;

/// `K[C] op R[B]`: the constant is the left operand.
pub struct Kv;

/// `R[B] op= R[C]`.
pub struct IVv;

/// `R[B] op= K[C]`.
pub struct IVk;

impl Form for Vk {
    const INPLACE: bool = false;

    #[inline(always)]
    unsafe fn operands(st: &St, o: impl Operands) -> (Value, Value) {
        // SAFETY: B is a register and C a constant index (H3).
        unsafe { (st.r(o.b()), st.k(o.c())) }
    }
}

impl Form for Kv {
    const INPLACE: bool = false;

    #[inline(always)]
    unsafe fn operands(st: &St, o: impl Operands) -> (Value, Value) {
        // SAFETY: B is a register and C a constant index (H3).
        unsafe { (st.k(o.c()), st.r(o.b())) }
    }
}

impl Form for IVv {
    const INPLACE: bool = true;

    #[inline(always)]
    unsafe fn operands(st: &St, o: impl Operands) -> (Value, Value) {
        // SAFETY: the operand window is the same as Vv.
        unsafe { Vv::operands(st, o) }
    }
}

/// In-place constant arithmetic after materialization proves the right operand is the
/// exact integer one. Using the ordinary arithmetic body also preserves subclass slots
/// and arbitrary-precision promotion; only the operand load changes.
pub struct IOne;

impl Form for IOne {
    const INPLACE: bool = true;

    #[inline(always)]
    unsafe fn operands(st: &St, o: impl Operands) -> (Value, Value) {
        // SAFETY: B is the same verified input register as the canonical VK form.
        (unsafe { st.r(o.b()) }, const { Value::int(1).unwrap() })
    }
}

impl Form for IVk {
    const INPLACE: bool = true;

    #[inline(always)]
    unsafe fn operands(st: &St, o: impl Operands) -> (Value, Value) {
        // SAFETY: the operand window is the same as Vk.
        unsafe { Vk::operands(st, o) }
    }
}

/// Immediate numeric operations; overflow and exceptional cases use the object runtime.
#[inline(always)]
fn fast(op: BinOp, x: Value, y: Value) -> Option<Value> {
    if x.is_int_or_bool() && y.is_int_or_bool() {
        let (a, b) = (x.as_int(), y.as_int());
        if x.is_bool() && y.is_bool() {
            let boolean = match op {
                BinOp::And => Some(x.as_bool() & y.as_bool()),
                BinOp::Xor => Some(x.as_bool() ^ y.as_bool()),
                BinOp::Or => Some(x.as_bool() | y.as_bool()),
                _ => None,
            };
            if let Some(boolean) = boolean {
                return Some(Value::from_bool(boolean));
            }
        }
        return match op {
            BinOp::Add => x.int_add(y),
            BinOp::Sub => x.int_sub(y),
            BinOp::Mul => x.int_mul(y),
            BinOp::TrueDiv if likely(b != 0) => Some(Value::from_f64(a as f64 / b as f64)),
            BinOp::FloorDiv | BinOp::Mod if likely(b != 0) => {
                let mut quotient = a / b;
                let mut remainder = a % b;
                if remainder != 0 && (remainder < 0) != (b < 0) {
                    quotient -= 1;
                    remainder += b;
                }
                if op == BinOp::Mod {
                    // SAFETY: |remainder| < |b| and `b` is an immediate int, so the remainder
                    // is one too: `Value::int` needs no range test (only `//` can overflow).
                    unsafe {
                        core::hint::assert_unchecked(
                            (Value::INT_MIN..=Value::INT_MAX).contains(&remainder),
                        );
                    }
                }
                Value::int(if op == BinOp::Mod {
                    remainder
                } else {
                    quotient
                })
            }
            BinOp::LShift if b >= 0 && a == 0 => Value::int(0),
            BinOp::LShift if (0..47).contains(&b) => {
                let shifted = a << b as u32;
                if shifted >> b as u32 == a {
                    Value::int(shifted)
                } else {
                    None
                }
            }
            BinOp::RShift if likely(b >= 0) => Value::int(a >> b.min(63) as u32),
            BinOp::Pow if (0..64).contains(&b) => int_power(a, b as u32).and_then(Value::int),
            BinOp::And => Value::int(a & b),
            BinOp::Xor => Value::int(a ^ b),
            BinOp::Or => Value::int(a | b),
            _ => None,
        };
    }
    // Every immediate int/bool converts exactly to binary64, including mixed operations.
    if (x.is_float() || x.is_int_or_bool()) && (y.is_float() || y.is_int_or_bool()) {
        let a = if x.is_float() {
            x.as_f64()
        } else {
            x.as_int() as f64
        };
        let b = if y.is_float() {
            y.as_f64()
        } else {
            y.as_int() as f64
        };
        return match op {
            BinOp::Add => Some(Value::from_f64(a + b)),
            BinOp::Sub => Some(Value::from_f64(a - b)),
            BinOp::Mul => Some(Value::from_f64(a * b)),
            BinOp::TrueDiv if likely(b != 0.0) => Some(Value::from_f64(a / b)),
            BinOp::Pow => float_power(a, b),
            _ => None,
        };
    }
    None
}

/// `x // y` or `x % y` for two numbers of which at least one is a float (the immediate-int
/// pair is [`fast`]'s) and a nonzero divisor: CPython's `float_floor_div`/`float_rem`.
/// `None` for any other operator or operands.
#[inline(always)]
fn float_floor_or_mod(op: BinOp, x: Value, y: Value) -> Option<Value> {
    if !matches!(op, BinOp::FloorDiv | BinOp::Mod)
        || !(x.is_float() || y.is_float())
        || !(x.is_float() || x.is_int_or_bool())
        || !(y.is_float() || y.is_int_or_bool())
    {
        return None;
    }
    let a = if x.is_float() {
        x.as_f64()
    } else {
        x.as_int() as f64
    };
    let b = if y.is_float() {
        y.as_f64()
    } else {
        y.as_int() as f64
    };
    if b == 0.0 {
        cold_path();
        return None;
    }
    Some(Value::from_f64(if op == BinOp::Mod {
        float_mod(a, b)
    } else {
        float_div_mod(a, b).0
    }))
}

/// CPython's `float_rem` for a nonzero divisor: `fmod`, then the sign of the divisor (a zero
/// remainder becomes a zero with the divisor's sign).
#[inline(always)]
fn float_mod(a: f64, b: f64) -> f64 {
    // Rust's `%` on `f64` is C's `fmod`.
    let remainder = a % b;
    if remainder == 0.0 {
        0.0_f64.copysign(b)
    } else if (b < 0.0) == (remainder < 0.0) {
        remainder
    } else {
        remainder + b
    }
}

/// CPython's `_float_div_mod` for a nonzero divisor: the floor quotient (snapped to the
/// nearest integral value) and the remainder, each with CPython's signed-zero rules.
#[inline(always)]
fn float_div_mod(a: f64, b: f64) -> (f64, f64) {
    let mut remainder = a % b;
    // `fmod` is exact, so `a - remainder` is very close to an exact multiple of `b`.
    let mut quotient = (a - remainder) / b;
    if remainder == 0.0 {
        remainder = 0.0_f64.copysign(b);
    } else if (b < 0.0) != (remainder < 0.0) {
        remainder += b;
        quotient -= 1.0;
    }
    let floor = if quotient == 0.0 {
        0.0_f64.copysign(a / b)
    } else {
        let floor = quotient.floor();
        if quotient - floor > 0.5 {
            floor + 1.0
        } else {
            floor
        }
    };
    (floor, remainder)
}

/// Whether `x op y` on these exact operands certainly runs no Python special method, so the
/// operator-frame probe ([`dunder::start`]) can be skipped: `str + str`, and `str % args` with
/// a str, tuple or immediate-number argument (`number::binary_op`'s first cases).
#[inline(always)]
const fn native_string_operator(op: BinOp, x: Value, y: Value) -> bool {
    x.is_str()
        && match op {
            BinOp::Add => y.is_str(),
            BinOp::Mod => y.is_str() || y.is_tuple() || y.is_int_or_bool() || y.is_float(),
            _ => false,
        }
}

/// `a ** exponent` for an immediate int base and a small non-negative exponent, exactly
/// (binary exponentiation in `i64`); `None` on overflow, where the object runtime takes over.
#[inline(always)]
fn int_power(base: i64, exponent: u32) -> Option<i64> {
    let (mut result, mut base, mut exponent) = (1_i64, base, exponent);
    while exponent != 0 {
        if exponent & 1 != 0 {
            result = result.checked_mul(base)?;
        }
        exponent >>= 1;
        if exponent != 0 {
            base = base.checked_mul(base)?;
        }
    }
    Some(result)
}

/// `a ** b` on floats where `float.__pow__` is exactly [`float::positive_power`]: a positive
/// finite base, a finite exponent and a normal or zero result (CPython's special cases are
/// all for zero, negative, infinite or NaN operands, and a result flagged `ERANGE` raises).
/// Every other case takes the object runtime.
#[inline(always)]
fn float_power(a: f64, b: f64) -> Option<Value> {
    if !(a > 0.0 && a.is_finite() && b.is_finite()) {
        return None;
    }
    let result = float::positive_power(a, b);
    // A subnormal result may set `ERANGE` in some C libraries, which CPython reports.
    (result.is_normal() || result == 0.0).then(|| Value::from_f64(result))
}

/// The generic arithmetic body: `R[A] = left op right` (H1: both operands are read first;
/// H2: `R[A]` is written only on success).
///
/// # Safety
/// Handler-body contract ([`crate::ops`]).
#[inline(always)]
pub unsafe fn arith<F: Form>(st: &mut St, o: impl Operands, op: BinOp) -> Ctl {
    // SAFETY: handler-body contract.
    let (x, y) = unsafe { F::operands(st, o) };
    let result = if let Some(value) = fast(op, x, y) {
        value
    } else {
        generic!(st, o);
        // Two exact ints (one outside the immediate range or an overflowing result): no
        // special method can run, so the integer arithmetic directly, in place or not (ints
        // are immutable). `@` keeps the protocol for its form-specific error message.
        if (x.is_int() || x.is_bigint()) && (y.is_int() || y.is_bigint()) && op != BinOp::MatMul {
            // `op` is constant in every opcode: one direct call per operator, shared by
            // all its operand forms. The generic limb fallback stays out of line.
            let value = slow!(st, o, match op {
                BinOp::Add => word_binary::<{ BinOp::Add as u32 }>(st.th, x, y),
                BinOp::Sub => word_binary::<{ BinOp::Sub as u32 }>(st.th, x, y),
                BinOp::Mul => word_binary::<{ BinOp::Mul as u32 }>(st.th, x, y),
                BinOp::And => word_binary::<{ BinOp::And as u32 }>(st.th, x, y),
                BinOp::Or => word_binary::<{ BinOp::Or as u32 }>(st.th, x, y),
                BinOp::Xor => word_binary::<{ BinOp::Xor as u32 }>(st.th, x, y),
                BinOp::LShift => word_binary::<{ BinOp::LShift as u32 }>(st.th, x, y),
                BinOp::RShift => word_binary::<{ BinOp::RShift as u32 }>(st.th, x, y),
                _ => int_binary(st.th, x, y, op as u32),
            });
            // SAFETY: A is a register of the running frame.
            unsafe { st.w(o.a(), value) };
            return Ctl::Next;
        }
        // Float `//` and `%` call the C library's `fmod`: in the generic variant only, so the
        // integer forms of these handlers stay leaves.
        if let Some(value) = float_floor_or_mod(op, x, y) {
            // SAFETY: A is a register of the running frame.
            unsafe { st.w(o.a(), value) };
            return Ctl::Next;
        }
        // `str + str` on exact strs (in place too: str is immutable): the concatenation
        // directly, without the generic binary-operator protocol.
        if matches!(op, BinOp::Add)
            && Gc::<Str>::exact(x).is_some()
            && Gc::<Str>::exact(y).is_some()
        {
            let value = slow!(st, o, str_concat(st.th, x, y));
            // SAFETY: A is a register of the running frame.
            unsafe { st.w(o.a(), value) };
            return Ctl::Next;
        }
        let form = if F::INPLACE {
            OperatorForm::InPlace
        } else {
            OperatorForm::Binary
        };
        // A plain Python special method runs as a frame of this driver.
        if !native_string_operator(op, x, y) {
            // SAFETY: handler-body contract; the instruction has no X word.
            let pushed = unsafe { dunder::start(st, o, Operator::Binary(op, form), x, y, o.a()) };
            if let Some(ctl) = pushed {
                return ctl;
            }
        }
        if F::INPLACE {
            slow!(st, o, inplace(st.th, x, y, op as u32))
        } else {
            slow!(st, o, binary(st.th, x, y, op as u32))
        }
    };
    // SAFETY: A is a register of the running frame.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// Instantiates the inline family body; operator and form become compile-time constants.
macro_rules! handlers {
    ($(($name:ident, $form:ty, $op:ident)),* $(,)?) => {$(
        #[doc = concat!("`", stringify!($name), "`: ", stringify!($op), " with ", stringify!($form), " operands.")]
        ///
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $name(st: &mut St, o: impl Operands) -> Ctl {
            // SAFETY: handler-body contract.
            unsafe { arith::<$form>(st, o, BinOp::$op) }
        }
    )*};
}

handlers! {
    (ADDVV, Vv, Add), (SUBVV, Vv, Sub), (MULVV, Vv, Mul), (MATMULVV, Vv, MatMul),
    (TRUEDIVVV, Vv, TrueDiv), (FLOORDIVVV, Vv, FloorDiv), (MODVV, Vv, Mod),
    (POWVV, Vv, Pow), (LSHIFTVV, Vv, LShift), (RSHIFTVV, Vv, RShift),
    (ANDVV, Vv, And), (XORVV, Vv, Xor), (ORVV, Vv, Or),
    (ADDVK, Vk, Add), (SUBVK, Vk, Sub), (MULVK, Vk, Mul), (MATMULVK, Vk, MatMul),
    (TRUEDIVVK, Vk, TrueDiv), (FLOORDIVVK, Vk, FloorDiv), (MODVK, Vk, Mod),
    (POWVK, Vk, Pow), (LSHIFTVK, Vk, LShift), (RSHIFTVK, Vk, RShift),
    (ANDVK, Vk, And), (XORVK, Vk, Xor), (ORVK, Vk, Or),
    (ADDKV, Kv, Add), (SUBKV, Kv, Sub), (MULKV, Kv, Mul), (MATMULKV, Kv, MatMul),
    (TRUEDIVKV, Kv, TrueDiv), (FLOORDIVKV, Kv, FloorDiv), (MODKV, Kv, Mod),
    (POWKV, Kv, Pow), (LSHIFTKV, Kv, LShift), (RSHIFTKV, Kv, RShift),
    (ANDKV, Kv, And), (XORKV, Kv, Xor), (ORKV, Kv, Or),
    (IADDVV, IVv, Add), (ISUBVV, IVv, Sub), (IMULVV, IVv, Mul), (IMATMULVV, IVv, MatMul),
    (ITRUEDIVVV, IVv, TrueDiv), (IFLOORDIVVV, IVv, FloorDiv), (IMODVV, IVv, Mod),
    (IPOWVV, IVv, Pow), (ILSHIFTVV, IVv, LShift), (IRSHIFTVV, IVv, RShift),
    (IANDVV, IVv, And), (IXORVV, IVv, Xor), (IORVV, IVv, Or),
    (IADDVK_ONE, IOne, Add), (ISUBVK_ONE, IOne, Sub),
    (IADDVK, IVk, Add), (ISUBVK, IVk, Sub), (IMULVK, IVk, Mul), (IMATMULVK, IVk, MatMul),
    (ITRUEDIVVK, IVk, TrueDiv), (IFLOORDIVVK, IVk, FloorDiv), (IMODVK, IVk, Mod),
    (IPOWVK, IVk, Pow), (ILSHIFTVK, IVk, LShift), (IRSHIFTVK, IVk, RShift),
    (IANDVK, IVk, And), (IXORVK, IVk, Xor), (IORVK, IVk, Or),
}

/// The operator whose discriminant is `code`.
const fn bin_op(code: u32) -> BinOp {
    BinOp::ALL[code as usize]
}

/// `x + y` on two exact strs (`string::concat`: an empty side returns the other unchanged,
/// as CPython does).
///
/// # Safety
/// `th` is the running thread with `pc` and `base` published (`slow!`); `x` and `y` are
/// exact strs.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn str_concat(th: *mut Thread, x: Value, y: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    let (Some(left), Some(right)) = (Gc::<Str>::exact(x), Gc::<Str>::exact(y)) else {
        return to_abi(number::binary_op(rt, BinOp::Add, x, y));
    };
    to_abi(objects::string::concat(rt, left, right))
}

/// The scalar opcode-specific leaf. The caller publishes the frame exactly as for
/// `int_binary`, since boxing a scalar result can refill a GC grant.
#[inline(never)]
unsafe fn word_binary<const OP: u32>(th: *mut Thread, x: Value, y: Value) -> u64 {
    // SAFETY: caller publishes the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(numeric::int_binary(rt, bin_op(OP), x, y))
}

/// Arithmetic on two exact ints; binary and in-place forms share the integer kernel.
///
/// # Safety
/// As [`binary`].
#[inline(never)]
pub unsafe extern "C" fn int_binary(th: *mut Thread, x: Value, y: Value, op: u32) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    // For powers and division the immediate pair has additional exact fast cases.
    to_abi(numeric::binary(rt, bin_op(op), x, y))
}

/// Slow path of the binary forms: `number::binary_op` (`POW` with modulus `None`).
///
/// # Safety
/// `th` is the running thread with `pc` and `base` published (`slow!`).
#[cold]
#[inline(never)]
pub unsafe extern "C" fn binary(th: *mut Thread, x: Value, y: Value, op: u32) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(number::binary_op(rt, bin_op(op), x, y))
}

/// Slow path of the in-place forms: `number::inplace_op`.
///
/// # Safety
/// As [`binary`].
#[cold]
#[inline(never)]
pub unsafe extern "C" fn inplace(th: *mut Thread, x: Value, y: Value, op: u32) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    // SAFETY: the published frame roots both operands; this slow path holds nothing else.
    to_abi(unsafe { number::inplace_op_from_frame(rt, bin_op(op), x, y) })
}
