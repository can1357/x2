//! `Atomics`: the atomic read-modify-write operations over integer typed arrays, for
//! `ArrayBuffer` and `SharedArrayBuffer` storage alike.
//!
//! The runtime runs one agent per interpreter, so every operation is trivially atomic: no
//! other agent can observe an intermediate state. `wait` therefore never sees a `notify`:
//! it answers `"not-equal"` or sleeps out a finite timeout (`"timed-out"`), and refuses an
//! unbounded wait, which nothing could ever end; `notify` wakes nobody and returns 0.
//!
//! Write operations refuse a typed array over an immutable buffer before reading any other
//! argument. Arguments are converted first; the span is looked up afterwards (a conversion
//! may detach or shrink the buffer, which is then a `TypeError`).

use std::time::Duration;

use abi::Value;
use objects::dict::{self, Dict};
use objects::{Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet};

use super::element::{self, ElemKind, float_value, to_index, to_integer_or_infinity};
use super::{JsTypedArray, typed_array};
use crate::js_runtime::ops_helpers::js_to_number;
use crate::js_runtime::{add_natives, arg, int_value, new_str, put, range_error, type_error};

/// A namespace function (receiver ignored).
const fn function(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

static FUNCTIONS: &[MethodDef] = &[
    function("add", add).with_js_length(3),
    function("and", and).with_js_length(3),
    function("compareExchange", compare_exchange).with_js_length(4),
    function("exchange", exchange).with_js_length(3),
    function("isLockFree", is_lock_free).with_js_length(1),
    function("load", load).with_sig(&LOAD).with_js_length(2),
    function("notify", notify).with_js_length(3),
    function("or", or).with_js_length(3),
    function("pause", pause),
    function("store", store).with_js_length(3),
    function("sub", sub).with_js_length(3),
    function("wait", wait).with_js_length(4),
    function("xor", xor).with_js_length(3),
];

/// Adds the `Atomics` namespace to the globals.
pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let namespace = dict::new(rt)?;
    put(rt, globals, "Atomics", namespace)?;
    let target = Gc::<Dict>::exact(namespace).expect("fresh dict");
    add_natives(rt, target, FUNCTIONS)
}

/// What an operation does to the buffer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    Write,
}

/// `ValidateIntegerTypedArray`: an in-bounds integer typed array (only `Int32Array` and
/// `BigInt64Array` when `waitable`), mutable for a write.
fn validate(rt: &mut Rt, value: &Value, waitable: bool, access: Access, method: &str) -> PyResult<ElemKind> {
    let Some(array) = typed_array(value) else {
        return Err(type_error(rt, format_args!("Atomics.{method}: the argument is not a typed array")));
    };
    if access == Access::Write && array.is_readonly() {
        return Err(type_error(rt, format_args!("Atomics.{method}: the typed array's ArrayBuffer is immutable")));
    }
    if array.span().is_none() {
        return Err(type_error(rt, format_args!("Atomics.{method}: the typed array's ArrayBuffer is detached")));
    }
    let kind = array.kind();
    let valid = if waitable {
        matches!(kind, ElemKind::I32 | ElemKind::BigI64)
    } else {
        !kind.is_float() && kind != ElemKind::U8Clamped
    };
    if !valid {
        let wanted = if waitable { "an Int32Array or BigInt64Array" } else { "an integer typed array" };
        return Err(type_error(rt, format_args!("Atomics.{method}: the argument is not {wanted}")));
    }
    Ok(kind)
}

/// `ValidateAtomicAccess`: the element index, below the current length.
fn access_index(rt: &mut Rt, array: &JsTypedArray, index: Value) -> PyResult<usize> {
    let index = to_index(rt, index, "atomic access index")?;
    if index >= array.length() {
        return Err(range_error(rt, "Invalid atomic access index"));
    }
    Ok(index)
}

/// `RevalidateAtomicAccess` after conversions: the element's address.
fn element_at(rt: &mut Rt, array: &JsTypedArray, index: usize) -> PyResult<*mut u8> {
    let Some((data, count)) = array.span() else {
        return Err(type_error(rt, "Atomics: the typed array's ArrayBuffer is detached"));
    };
    if index >= count {
        return Err(range_error(rt, "Invalid atomic access index"));
    }
    Ok(data.wrapping_add(index << array.kind().shift()))
}

/// The all-ones mask of an element's width.
fn mask(kind: ElemKind) -> u64 {
    if kind.width() == 8 { u64::MAX } else { (1 << (kind.width() * 8)) - 1 }
}

/// A converted operand: its element bits and its JS value (`ToIntegerOrInfinity` as a
/// Number, or the BigInt itself), as `store` returns it.
fn operand(rt: &mut Rt, kind: ElemKind, value: Value) -> PyResult<(u64, Value)> {
    if kind.is_bigint() {
        let bits = element::to_bigint64(rt, value)?;
        return Ok((bits, element::decode(rt, kind, bits)?));
    }
    let integer = to_integer_or_infinity(rt, value)?;
    let shown = if integer.abs() < 9_007_199_254_740_992.0 { int_value(integer as i64) } else { float_value(integer) };
    Ok((element::from_number(kind, integer) & mask(kind), shown))
}

/// The read-modify-write operations.
#[derive(Clone, Copy)]
enum Op {
    Add,
    Sub,
    And,
    Or,
    Xor,
    Exchange,
}

fn read_modify_write(rt: &mut Rt, args: &[Value], op: Op, method: &str) -> PyResult<Value> {
    let target = arg(args, 0);
    let kind = validate(rt, &target, false, Access::Write, method)?;
    let array = typed_array(&target).expect("validated typed array");
    let index = access_index(rt, array, arg(args, 1))?;
    let (bits, _) = operand(rt, kind, arg(args, 2))?;
    let at = element_at(rt, array, index)?;
    // SAFETY: `element_at` checked the element lies inside the live, writable span; nothing
    // runs guest code until the store.
    let old = unsafe { element::load(at, kind.width()) } & mask(kind);
    let new = match op {
        Op::Add => old.wrapping_add(bits),
        Op::Sub => old.wrapping_sub(bits),
        Op::And => old & bits,
        Op::Or => old | bits,
        Op::Xor => old ^ bits,
        Op::Exchange => bits,
    } & mask(kind);
    // SAFETY: as above.
    unsafe { element::store(at, kind.width(), new) };
    element::decode(rt, kind, old)
}

fn add(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    read_modify_write(rt, args, Op::Add, "add")
}

fn sub(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    read_modify_write(rt, args, Op::Sub, "sub")
}

fn and(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    read_modify_write(rt, args, Op::And, "and")
}

fn or(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    read_modify_write(rt, args, Op::Or, "or")
}

fn xor(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    read_modify_write(rt, args, Op::Xor, "xor")
}

fn exchange(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    read_modify_write(rt, args, Op::Exchange, "exchange")
}

/// `compareExchange(ta, index, expected, replacement)`: the old value; stores `replacement`
/// when the element equals `expected` (compared as element bits).
fn compare_exchange(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = arg(args, 0);
    let kind = validate(rt, &target, false, Access::Write, "compareExchange")?;
    let array = typed_array(&target).expect("validated typed array");
    let index = access_index(rt, array, arg(args, 1))?;
    let (expected, _) = operand(rt, kind, arg(args, 2))?;
    let (replacement, _) = operand(rt, kind, arg(args, 3))?;
    let at = element_at(rt, array, index)?;
    // SAFETY: `element_at` checked the element lies inside the live, writable span.
    let old = unsafe { element::load(at, kind.width()) } & mask(kind);
    if old == expected {
        // SAFETY: as above.
        unsafe { element::store(at, kind.width(), replacement) };
    }
    element::decode(rt, kind, old)
}

fn load(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    load_from(rt, arg(args, 0), arg(args, 1))
}

/// `load(target, index)`.
fn load_from(rt: &mut Rt, target: Value, index: Value) -> PyResult<Value> {
    let kind = validate(rt, &target, false, Access::Read, "load")?;
    let array = typed_array(&target).expect("validated typed array");
    let index = access_index(rt, array, index)?;
    let at = element_at(rt, array, index)?;
    // SAFETY: `element_at` checked the element lies inside the live span.
    let bits = unsafe { element::load(at, kind.width()) };
    element::decode(rt, kind, bits)
}

/// The typed entry of `load` (ADR 0184) for a number index: reads the typed array's memory,
/// raises for another target or index, allocates a BigInt element or an error.
static LOAD: NativeSig = NativeSig {
    entry: load_typed as *const (),
    thread: true,
    args: &[SigArg::Value, SigArg::F64],
    ret: SigRet::Value,
    effects: SigEffects::READS.union(SigEffects::THROWS).union(SigEffects::ALLOCATES),
};

/// [`LOAD`]: the index a number, which `ToIndex` reads as the same `Number` value an int or a
/// float holding it is.
///
/// # Safety
/// `th` is the running thread, with the caller's instruction published.
unsafe extern "C" fn load_typed(th: *mut abi::Thread, target: Value, index: f64) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    objects::to_abi(load_from(rt, target, Value::from_f64(index)))
}

/// `store(ta, index, value)`: the converted value (not the stored, wrapped bits).
fn store(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = arg(args, 0);
    let kind = validate(rt, &target, false, Access::Write, "store")?;
    let array = typed_array(&target).expect("validated typed array");
    let index = access_index(rt, array, arg(args, 1))?;
    let (bits, value) = operand(rt, kind, arg(args, 2))?;
    let at = element_at(rt, array, index)?;
    // SAFETY: `element_at` checked the element lies inside the live, writable span.
    unsafe { element::store(at, kind.width(), bits) };
    Ok(value)
}

fn is_lock_free(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let size = to_integer_or_infinity(rt, arg(args, 0))?;
    Ok(Value::from_bool(matches!(size as i64, 1 | 2 | 4 | 8) && size.fract() == 0.0))
}

/// `wait(ta, index, value, timeout)` on a `SharedArrayBuffer`-backed `Int32Array` or
/// `BigInt64Array`.
fn wait(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = arg(args, 0);
    let kind = validate(rt, &target, true, Access::Read, "wait")?;
    let array = typed_array(&target).expect("validated typed array");
    let shared = super::array_buffer(&array.buffer()).is_some_and(super::JsArrayBuffer::is_shared);
    if !shared {
        return Err(type_error(rt, "Atomics.wait: the typed array is not backed by a SharedArrayBuffer"));
    }
    let index = access_index(rt, array, arg(args, 1))?;
    let (expected, _) = operand(rt, kind, arg(args, 2))?;
    let timeout = arg(args, 3);
    let timeout = if timeout.is_undefined() { f64::INFINITY } else { js_to_number(rt, timeout)? };
    let timeout = if timeout.is_nan() { f64::INFINITY } else { timeout.max(0.0) };
    let at = element_at(rt, array, index)?;
    // SAFETY: `element_at` checked the element lies inside the live span.
    let current = unsafe { element::load(at, kind.width()) } & mask(kind);
    if current != expected {
        return new_str(rt, "not-equal");
    }
    if timeout.is_infinite() {
        return Err(type_error(rt, "Atomics.wait: no other agent exists to notify this one, so an unbounded wait never ends"));
    }
    std::thread::sleep(Duration::from_secs_f64(timeout / 1000.0));
    new_str(rt, "timed-out")
}

/// `notify(ta, index, count)`: wakes nobody (no agent can be waiting); 0.
fn notify(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = arg(args, 0);
    validate(rt, &target, true, Access::Read, "notify")?;
    let array = typed_array(&target).expect("validated typed array");
    access_index(rt, array, arg(args, 1))?;
    let count = arg(args, 2);
    if !count.is_undefined() {
        to_integer_or_infinity(rt, count)?;
    }
    if array.span().is_none() {
        return Err(type_error(rt, "Atomics.notify: the typed array's ArrayBuffer is detached"));
    }
    Ok(int_value(0))
}

/// `pause(iterationNumber)`: a spin-wait hint.
fn pause(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let hint = arg(args, 0);
    if !hint.is_undefined() {
        let integral = hint.is_int() || (hint.is_float() && hint.as_f64().fract() == 0.0);
        if !integral {
            return Err(type_error(rt, "Atomics.pause: the argument must be an integral Number"));
        }
    }
    core::hint::spin_loop();
    Ok(Value::UNDEFINED)
}
