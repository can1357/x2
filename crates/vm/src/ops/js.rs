//! `JavaScript` / `TypeScript` handler bodies: `JS_BINOP`, `JS_BINOP_K`, `JS_UNARY`,
//! `JS_BR_TRUTHY`, `JS_BR_CMP`, `JS_GET_PROP`, `JS_SET_PROP`, `JS_LOAD_METHOD`,
//! `JS_GET_ELEM` and `JS_SET_ELEM`.
//!
//! Every body tries an inline fast path on immediates and exact containers (numbers as
//! immediate ints or floats, exact `dict` objects, exact `list` arrays, exact `str`
//! strings) and otherwise calls [`crate::js_runtime`] through `slow!`. Nothing here touches
//! the Python opcodes or the Python types' behaviour.
//!
//! # Method receivers (`JS_LOAD_METHOD`)
//!
//! `R[A]` receives the callable and `R[A+2]` the receiver or `NO_SELF`, as for
//! `LOAD_METHOD`, so `CALL_METHOD` runs the call:
//! - an exact function whose code has `CodeFlags::JS_THIS` (slot 0 is `this`) or
//!   `CodeFlags::METHOD` (a class method) gets the object as receiver: `obj.m()` binds
//!   `this = obj`;
//! - any other function stored as an own property (an arrow function, a function not using
//!   `this`, a Python function in a dict) gets `NO_SELF`: `{ f: (x) => x + 1 }.f(5)` passes
//!   `5` as `x`;
//! - native prototype methods (`Array.prototype.push`, …) and Python objects are resolved by
//!   [`js_runtime::js_load_method_slow`], which applies the same rule and defers to Python's
//!   `LOAD_METHOD` for Python receivers.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "JavaScript numbers are f64 and its bitwise operators truncate to 32 bits by definition"
)]

use abi::{Ctl, St, Thread, Value};
use compiler::CodeFlags;
use compiler::opflags::{
    JS_OP_ADD, JS_OP_AEQ, JS_OP_ANE, JS_OP_BITAND, JS_OP_BITOR, JS_OP_BITXOR, JS_OP_DIV,
    JS_OP_GE, JS_OP_GT, JS_OP_LE, JS_OP_LT, JS_OP_MOD, JS_OP_MUL, JS_OP_SEQ, JS_OP_SHL,
    JS_OP_SHR, JS_OP_SNE, JS_OP_SUB, JS_OP_USHR, JS_UNARY_BITNOT, JS_UNARY_BOOL, JS_UNARY_NEG,
    JS_UNARY_NOT, JS_UNARY_POS,
};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Gc, Rt, to_abi, unit_to_abi};

use crate::code::attr_site;
use crate::function::Function;
use crate::js_runtime;
use crate::operand::Operands;
use crate::slow::{branch, slow};
use crate::state::VmThread;

// ── fast paths ──────────────────────────────────────────────────────────────────────

/// An immediate int as an `f64` number, or a float; `None` for every other value.
#[inline(always)]
const fn number(value: Value) -> Option<f64> {
    if value.is_int() {
        Some(value.as_int() as f64)
    } else if value.is_float() {
        Some(value.as_f64())
    } else {
        None
    }
}

/// An `i64` result as an immediate int, or as a float outside the immediate range.
#[inline(always)]
fn int_or_float(result: i64) -> Value {
    Value::int(result).unwrap_or_else(|| Value::from_f64(result as f64))
}

/// A 32-bit integer result (always in the immediate range).
#[inline(always)]
fn int32(result: i64) -> Value {
    int_or_float(result)
}

/// `op` on two immediate ints, `None` for the sub-ops left to the slow path (`**`, `in`,
/// `instanceof`).
#[inline(always)]
fn int_binop(op: u32, x: Value, y: Value) -> Option<Value> {
    let (a, b) = (x.as_int(), y.as_int());
    Some(match op {
        JS_OP_ADD => x
            .int_add(y)
            .unwrap_or_else(|| Value::from_f64(a as f64 + b as f64)),
        JS_OP_SUB => x
            .int_sub(y)
            .unwrap_or_else(|| Value::from_f64(a as f64 - b as f64)),
        JS_OP_MUL => {
            if (a == 0 && b < 0) || (b == 0 && a < 0) {
                Value::from_f64(-0.0)
            } else {
                x.int_mul(y)
                    .unwrap_or_else(|| Value::from_f64(a as f64 * b as f64))
            }
        }
        JS_OP_DIV => Value::from_f64(a as f64 / b as f64),
        JS_OP_MOD => {
            if b == 0 {
                Value::from_f64(f64::NAN)
            } else {
                // Truncated remainder with the dividend's sign; a zero from a negative
                // dividend is `-0`.
                let rem = a % b;
                if rem == 0 && a < 0 {
                    Value::from_f64(-0.0)
                } else {
                    int_or_float(rem)
                }
            }
        }
        JS_OP_BITAND => int32(i64::from((a as i32) & (b as i32))),
        JS_OP_BITOR => int32(i64::from((a as i32) | (b as i32))),
        JS_OP_BITXOR => int32(i64::from((a as i32) ^ (b as i32))),
        JS_OP_SHL => int32(i64::from((a as i32).wrapping_shl((b as u32) & 31))),
        JS_OP_SHR => int32(i64::from((a as i32).wrapping_shr((b as u32) & 31))),
        JS_OP_USHR => int32(i64::from((a as u32).wrapping_shr((b as u32) & 31))),
        JS_OP_SEQ | JS_OP_AEQ => Value::from_bool(a == b),
        JS_OP_SNE | JS_OP_ANE => Value::from_bool(a != b),
        JS_OP_LT => Value::from_bool(a < b),
        JS_OP_LE => Value::from_bool(a <= b),
        JS_OP_GT => Value::from_bool(a > b),
        JS_OP_GE => Value::from_bool(a >= b),
        _ => return None,
    })
}

/// `op` on two numbers at least one of which is a float.
#[inline(always)]
fn float_binop(op: u32, a: f64, b: f64) -> Option<Value> {
    let int32_of = js_runtime::js_to_int32_f64;
    Some(match op {
        JS_OP_ADD => Value::from_f64(a + b),
        JS_OP_SUB => Value::from_f64(a - b),
        JS_OP_MUL => Value::from_f64(a * b),
        JS_OP_DIV => Value::from_f64(a / b),
        JS_OP_MOD => Value::from_f64(a % b),
        JS_OP_BITAND => int32(i64::from(int32_of(a) & int32_of(b))),
        JS_OP_BITOR => int32(i64::from(int32_of(a) | int32_of(b))),
        JS_OP_BITXOR => int32(i64::from(int32_of(a) ^ int32_of(b))),
        JS_OP_SHL => int32(i64::from(
            int32_of(a).wrapping_shl((int32_of(b) as u32) & 31),
        )),
        JS_OP_SHR => int32(i64::from(
            int32_of(a).wrapping_shr((int32_of(b) as u32) & 31),
        )),
        JS_OP_USHR => int32(i64::from(
            (int32_of(a) as u32).wrapping_shr((int32_of(b) as u32) & 31),
        )),
        JS_OP_SEQ | JS_OP_AEQ => Value::from_bool(a == b),
        JS_OP_SNE | JS_OP_ANE => Value::from_bool(a != b),
        JS_OP_LT => Value::from_bool(a < b),
        JS_OP_LE => Value::from_bool(a <= b),
        JS_OP_GT => Value::from_bool(a > b),
        JS_OP_GE => Value::from_bool(a >= b),
        _ => return None,
    })
}

/// `op` decided without running anything or allocating: numbers, and strict
/// (in)equality of any two values. `None` means "ask the slow path".
#[inline(always)]
fn fast_binop(op: u32, x: Value, y: Value) -> Option<Value> {
    if x.is_int() && y.is_int() {
        return int_binop(op, x, y);
    }
    if let (Some(a), Some(b)) = (number(x), number(y)) {
        return float_binop(op, a, b);
    }
    match op {
        JS_OP_SEQ => Some(Value::from_bool(js_runtime::js_strict_eq(x, y))),
        JS_OP_SNE => Some(Value::from_bool(!js_runtime::js_strict_eq(x, y))),
        _ => None,
    }
}

/// `op` on an int, float, bool, `null` or `undefined`, without running anything;
/// `None` for the sub-ops and values left to the slow path.
#[inline(always)]
fn fast_unary(op: u32, value: Value) -> Option<Value> {
    match op {
        JS_UNARY_NOT => return Some(Value::from_bool(!js_runtime::js_truthy(value))),
        JS_UNARY_BOOL => return Some(Value::from_bool(js_runtime::js_truthy(value))),
        _ => {}
    }
    if value.is_int() {
        let a = value.as_int();
        return match op {
            JS_UNARY_POS => Some(value),
            JS_UNARY_NEG if a == 0 => Some(Value::from_f64(-0.0)),
            JS_UNARY_NEG => Some(int_or_float(-a)),
            JS_UNARY_BITNOT => Some(int32(i64::from(!(a as i32)))),
            _ => None,
        };
    }
    // ToNumber of the remaining primitives decided here.
    let number = if value.is_float() {
        value.as_f64()
    } else if value.is_bool() {
        f64::from(u8::from(value.as_bool()))
    } else if value.is_none() {
        0.0
    } else if value.is_undefined() {
        f64::NAN
    } else {
        return None;
    };
    match op {
        JS_UNARY_POS => Some(Value::from_f64(number)),
        JS_UNARY_NEG => Some(Value::from_f64(-number)),
        JS_UNARY_BITNOT => Some(int32(i64::from(!js_runtime::js_to_int32_f64(number)))),
        _ => None,
    }
}

/// The receiver `JS_LOAD_METHOD` pairs with an own property `value` of `object` (module
/// docs): the object for `JS_THIS` and `METHOD` functions, `NO_SELF` otherwise.
#[inline(always)]
fn own_method_receiver(object: Value, value: Value) -> Value {
    match Gc::<Function>::exact(value) {
        Some(function)
            if function.code().has_flags(CodeFlags::JS_THIS)
                || function.code().has_flags(CodeFlags::METHOD) =>
        {
            object
        }
        _ => Value::NO_SELF,
    }
}

/// `object.name` decided without running anything: an own key of an exact `dict`, the
/// `length` of an exact `list` or `str`.
#[inline(always)]
fn fast_get_prop(object: Value, name: Value) -> Option<Value> {
    let name = Gc::<Str>::exact(name)?;
    if let Some(map) = Gc::<Dict>::exact(object) {
        return dict::get_str(map, name);
    }
    if string::narrow_units(&name) != Some(b"length".as_slice()) {
        return None;
    }
    if let Some(items) = Gc::<List>::exact(object) {
        Value::int(list::len(items) as i64)
    } else {
        Value::int(string::utf16_len(Gc::<Str>::exact(object)?) as i64)
    }
}

/// `object[key]` decided without running anything: a non-negative int index of an exact
/// `list` (`undefined` past the end), a string key present in an exact `dict`.
#[inline(always)]
fn fast_get_elem(object: Value, key: Value) -> Option<Value> {
    if let Some(items) = Gc::<List>::exact(object) {
        if !key.is_int() || key.as_int() < 0 {
            return None;
        }
        return Some(list::item_at(items, key.as_int() as usize).unwrap_or(Value::UNDEFINED));
    }
    dict::get_str(Gc::<Dict>::exact(object)?, Gc::<Str>::exact(key)?)
}

// ── slow paths ──────────────────────────────────────────────────────────────────────

/// Slow path of `JS_BINOP`/`JS_BINOP_K` (and of `JS_BR_CMP` with the matching sub-op).
///
/// # Safety
/// `th` is the running thread with `pc` and `base` published (`slow!`).
#[cold]
#[inline(never)]
unsafe extern "C" fn binop_slow(th: *mut Thread, op: u32, x: Value, y: Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    to_abi(js_runtime::js_binop_slow(vm, op, x, y))
}

/// Slow path of `JS_UNARY`.
///
/// # Safety
/// As [`binop_slow`].
#[cold]
#[inline(never)]
unsafe extern "C" fn unary_slow(th: *mut Thread, op: u32, value: Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    to_abi(js_runtime::js_unary_slow(vm, op, value))
}

/// Slow path of `JS_GET_PROP`.
///
/// # Safety
/// As [`binop_slow`].
#[cold]
#[inline(never)]
unsafe extern "C" fn get_prop_slow(th: *mut Thread, object: Value, name: Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    to_abi(js_runtime::js_get_prop_slow(vm, object, name))
}

/// Slow path of `JS_SET_PROP`.
///
/// # Safety
/// As [`binop_slow`].
#[cold]
#[inline(never)]
unsafe extern "C" fn set_prop_slow(
    th: *mut Thread,
    object: Value,
    name: Value,
    value: Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    unit_to_abi(js_runtime::js_set_prop_slow(vm, object, name, value))
}

/// Slow path of `JS_LOAD_METHOD`: returns the callable and writes the receiver (or
/// `NO_SELF`) to `receiver` only on success.
///
/// # Safety
/// As [`binop_slow`]; `receiver` is the verified `R[A+2]` slot of the running frame.
#[cold]
#[inline(never)]
unsafe extern "C" fn load_method_slow(
    th: *mut Thread,
    object: Value,
    name: Value,
    receiver: *mut Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    to_abi(
        js_runtime::js_load_method_slow(vm, object, name).map(|(callable, self_value)| {
            // SAFETY: verified output slot, written after the lookup succeeded.
            unsafe { receiver.write(self_value) };
            callable
        }),
    )
}

/// Slow path of `JS_GET_ELEM`.
///
/// # Safety
/// As [`binop_slow`].
#[cold]
#[inline(never)]
unsafe extern "C" fn get_elem_slow(th: *mut Thread, object: Value, key: Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    to_abi(js_runtime::js_get_elem_slow(vm, object, key))
}

/// Slow path of `JS_SET_ELEM`.
///
/// # Safety
/// As [`binop_slow`].
#[cold]
#[inline(never)]
unsafe extern "C" fn set_elem_slow(
    th: *mut Thread,
    object: Value,
    key: Value,
    value: Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    unit_to_abi(js_runtime::js_set_elem_slow(vm, object, key, value))
}

// ── bodies ──────────────────────────────────────────────────────────────────────────

/// `R[A] = binop(x, y, op)`: the fast path, else [`binop_slow`].
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
unsafe fn binop_into(st: &mut St, o: impl Operands, op: u32, x: Value, y: Value) -> Ctl {
    let value = if let Some(value) = fast_binop(op, x, y) {
        value
    } else {
        slow!(st, o, binop_slow(st.th, op, x, y))
    };
    // SAFETY: A is a verified register (H2: written only on success).
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// `JS_BINOP A, B, C + X:FLG`: `R[A] = R[B] <op X> R[C]`.
///
/// # Safety
/// Handler-body contract ([`crate::ops`]).
#[inline(always)]
pub unsafe fn JS_BINOP(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands; the X word exists.
    let (x, y, op) = unsafe { (st.r(o.b()), st.r(o.c()), st.fetch().bits()) };
    // SAFETY: handler-body contract.
    unsafe { binop_into(st, o, op, x, y) }
}

/// `JS_BINOP_K A, B, C + X:FLG`: `R[A] = R[B] <op X> K[C]`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_BINOP_K(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands; the X word exists.
    let (x, y, op) = unsafe { (st.r(o.b()), st.k(o.c()), st.fetch().bits()) };
    // SAFETY: handler-body contract.
    unsafe { binop_into(st, o, op, x, y) }
}

/// `JS_UNARY A, B, C`: `R[A] = <op C> R[B]`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_UNARY(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified input register.
    let value = unsafe { st.r(o.b()) };
    let op = o.c() as u32;
    let result = if let Some(result) = fast_unary(op, value) {
        result
    } else {
        slow!(st, o, unary_slow(st.th, op, value))
    };
    // SAFETY: verified destination register.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// `JS_BR_TRUTHY A, B + X:J`: jump by X when `ToBoolean(R[A])` is `B != 0`. `ToBoolean`
/// never runs code, so there is no slow path.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_BR_TRUTHY(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified register; the X word exists.
    let (value, jump) = unsafe { (st.r(o.a()), st.fetch().x_displacement()) };
    if js_runtime::js_truthy(value) == (o.b() != 0) {
        branch!(st, o, jump);
    }
    Ctl::Next
}

/// `JS_BR_CMP A, B, C + X:J`: jump by X when `R[A] <cmp> R[B]` equals the sense, with
/// `C = (cmp << 1) | sense`. Comparison ids `0..=7` are the `JS_BINOP` sub-ops
/// `JS_OP_SEQ..=JS_OP_GE` in the same order.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_BR_CMP(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified registers; the X word exists.
    let (x, y, jump) = unsafe { (st.r(o.a()), st.r(o.b()), st.fetch().x_displacement()) };
    let flags = o.c() as u32;
    let op = JS_OP_SEQ + (flags >> 1);
    let result = if let Some(result) = fast_binop(op, x, y) {
        result
    } else {
        slow!(st, o, binop_slow(st.th, op, x, y))
    };
    if js_runtime::js_truthy(result) == (flags & 1 != 0) {
        branch!(st, o, jump);
    }
    Ctl::Next
}

/// `JS_GET_PROP A, B, C`: `R[A] = R[B].name` with `name = attr[C]`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_GET_PROP(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands; immutable site name.
    let (object, name) = unsafe { (st.r(o.b()), (*attr_site(st, o.c())).name) };
    let value = if let Some(value) = fast_get_prop(object, name) {
        value
    } else {
        slow!(st, o, get_prop_slow(st.th, object, name))
    };
    // SAFETY: verified destination register.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// `JS_SET_PROP A, B, C`: `R[B].name = R[A]` with `name = attr[C]`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_SET_PROP(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands; immutable site name.
    let (value, object, name) =
        unsafe { (st.r(o.a()), st.r(o.b()), (*attr_site(st, o.c())).name) };
    // A store can allocate, resize and needs the barrier: always the slow path.
    let _ = slow!(st, o, set_prop_slow(st.th, object, name, value));
    Ctl::Next
}

/// `JS_LOAD_METHOD A, B, C`: `R[A]` = the callable `R[B].name`, `R[A+2]` = its receiver or
/// `NO_SELF` (module docs).
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_LOAD_METHOD(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands; immutable site name.
    let (object, name) = unsafe { (st.r(o.b()), (*attr_site(st, o.c())).name) };
    let own = match (Gc::<Dict>::exact(object), Gc::<Str>::exact(name)) {
        (Some(map), Some(key)) => dict::get_str(map, key),
        _ => None,
    };
    if let Some(callable) = own {
        // SAFETY: verified F6 window: A and A+2 are registers.
        unsafe {
            st.w(o.a() + 2, own_method_receiver(object, callable));
            st.w(o.a(), callable);
        }
        return Ctl::Next;
    }
    let receiver = st.base.wrapping_add(o.a() + 2);
    let callable = slow!(st, o, load_method_slow(st.th, object, name, receiver));
    // SAFETY: verified destination; the slow path wrote the receiver on success.
    unsafe { st.w(o.a(), callable) };
    Ctl::Next
}

/// `JS_GET_ELEM A, B, C + X:I_ITEM`: `R[A] = R[B][R[C]]`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_GET_ELEM(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands; the X word (item site) exists and is consumed once.
    let (object, key) = unsafe {
        let _site = st.fetch();
        (st.r(o.b()), st.r(o.c()))
    };
    let value = if let Some(value) = fast_get_elem(object, key) {
        value
    } else {
        slow!(st, o, get_elem_slow(st.th, object, key))
    };
    // SAFETY: verified destination register.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// `JS_SET_ELEM A, B, C + X:I_ITEM`: `R[B][R[C]] = R[A]`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_SET_ELEM(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands; the X word (item site) exists and is consumed once.
    let (value, object, key) = unsafe {
        let _site = st.fetch();
        (st.r(o.a()), st.r(o.b()), st.r(o.c()))
    };
    if let Some(items) = Gc::<List>::exact(object)
        && key.is_int()
        && let Ok(index) = usize::try_from(key.as_int())
        && index < list::len(items)
    {
        // SAFETY: `index < len` was checked just above with nothing run in between; the
        // driver exclusively owns the thread for the borrow.
        unsafe { list::set_item_unchecked(Rt::from_thread_ref(st.th), items, index, value) };
        return Ctl::Next;
    }
    let _ = slow!(st, o, set_elem_slow(st.th, object, key, value));
    Ctl::Next
}
