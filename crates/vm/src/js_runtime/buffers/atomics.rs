//! `Atomics`: the atomic read-modify-write operations over integer typed arrays, for
//! `ArrayBuffer` and `SharedArrayBuffer` storage alike.
//!
//! A `SharedArrayBuffer`'s bytes are shared by the agents of every interpreter holding its
//! store (`node:worker_threads` workers, ADR 0194). Every operation is a sequentially
//! consistent hardware atomic on the element (stores are 16-byte aligned, so every typed
//! array element over one is aligned); an element of an unaligned owned `ArrayBuffer`,
//! which no other agent can reach, is accessed plainly.
//!
//! `wait` and `notify` share one process-wide waiter list keyed by the element's address,
//! the same in every interpreter. `wait` checks the value and enqueues itself under the
//! list's lock, so no `notify` is lost, then sleeps with its GIL released, waking every
//! 100 ms to service its thread's polls (signals, `Worker.terminate`). `notify` wakes
//! waiters of that address in FIFO order.
//! The single-threaded browser rejects blocking waits.
//!
//! Write operations refuse a typed array over an immutable buffer before reading any other
//! argument. The initial length is captured before conversion. The span is checked again
//! afterwards because a conversion may have detached or shrunk the buffer.

use core::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use abi::Value;
use objects::dict::{self, Dict};
use objects::{Gc, Intrinsic, MethodDef, NativeFn, PyResult, Rt, descr, int};

use super::element::{self, ElemKind, float_value, to_integer_or_infinity};
use super::{JsTypedArray, typed_array};
use crate::js_runtime::ops_helpers::js_to_number;
use crate::js_runtime::{arg, bigint, int_value, name, new_str, properties, put, range_error, type_error, vm_of};

/// A namespace function (receiver ignored).
const fn function(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

static FUNCTIONS: &[MethodDef] = &[
    function("add", add).as_intrinsic(Intrinsic::AtomicsAdd).with_js_length(3),
    function("and", and).as_intrinsic(Intrinsic::AtomicsAnd).with_js_length(3),
    function("compareExchange", compare_exchange).as_intrinsic(Intrinsic::AtomicsCompareExchange).with_js_length(4),
    function("exchange", exchange).as_intrinsic(Intrinsic::AtomicsExchange).with_js_length(3),
    function("isLockFree", is_lock_free).with_js_length(1),
    function("load", load).as_intrinsic(Intrinsic::AtomicsLoad).with_js_length(2),
    function("notify", notify).with_js_length(3),
    function("or", or).as_intrinsic(Intrinsic::AtomicsOr).with_js_length(3),
    function("pause", pause),
    function("store", store).as_intrinsic(Intrinsic::AtomicsStore).with_js_length(3),
    function("sub", sub).as_intrinsic(Intrinsic::AtomicsSub).with_js_length(3),
    function("wait", wait).with_js_length(4),
    function("xor", xor).as_intrinsic(Intrinsic::AtomicsXor).with_js_length(3),
];

/// Adds the `Atomics` namespace to the globals.
pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let namespace = dict::new(rt)?;
    put(rt, globals, "Atomics", namespace)?;
    let target = Gc::<Dict>::exact(namespace).expect("fresh dict");
    let hidden = properties::Attributes { writable: true, enumerable: false, configurable: true };
    for def in FUNCTIONS {
        let key = name(rt, def.name)?;
        let function = descr::new_native_function(rt, def, Value::NONE)?;
        properties::install_data(rt, target, key, function, hidden)?;
    }
    Ok(())
}

/// What an operation does to the buffer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    Write,
}

const INVALID_VIEW: &str = "Underlying ArrayBuffer has been detached from the view or out-of-bounds";
const INVALID_INDEX: &str = "Access index out of bounds for atomic access.";

/// `ValidateIntegerTypedArray`: an in-bounds integer typed array (only `Int32Array` and
/// `BigInt64Array` when `waitable`), mutable for a write. Returns its initial length.
fn validate<'a>(rt: &mut Rt, value: &'a Value, waitable: bool, access: Access, method: &str) -> PyResult<(&'a JsTypedArray, usize)> {
    let Some(array) = typed_array(value) else {
        return Err(type_error(rt, "Argument needs to be a typed array."));
    };
    if access == Access::Write && array.is_readonly() {
        return Err(type_error(rt, format_args!("Atomics.{method}: the typed array's ArrayBuffer is immutable")));
    }
    let Some((_, count)) = array.span() else {
        return Err(type_error(rt, INVALID_VIEW));
    };
    if waitable && !matches!(array.kind(), ElemKind::I32 | ElemKind::BigI64) {
        return Err(type_error(rt, format_args!("Atomics.{method}: the argument is not an Int32Array or BigInt64Array")));
    }
    if !array.kind().supports_atomics() {
        return Err(type_error(
            rt,
            "Typed array argument must be an Int8Array, Int16Array, Int32Array, Uint8Array, Uint16Array, Uint32Array, BigInt64Array, or BigUint64Array.",
        ));
    }
    Ok((array, count))
}

/// `ValidateAtomicAccess`: the index must fit the length captured before `ToIndex`.
fn access_index(rt: &mut Rt, count: usize, index: Value) -> PyResult<usize> {
    let integer = to_integer_or_infinity(rt, index)?;
    if integer < 0.0 {
        return Err(range_error(rt, "accessIndex cannot be negative"));
    }
    if integer >= 9_007_199_254_740_992.0 {
        return Err(range_error(rt, "accessIndex larger than (2 ** 53) - 1"));
    }
    if integer >= count as f64 {
        return Err(range_error(rt, INVALID_INDEX));
    }
    Ok(integer as usize)
}

/// `RevalidateAtomicAccess` after conversions: the element's address.
fn element_at(rt: &mut Rt, array: &JsTypedArray, index: usize) -> PyResult<*mut u8> {
    match array.span() {
        Some((data, count)) if index < count => Ok(data.wrapping_add(index << array.kind().shift())),
        _ => Err(type_error(rt, INVALID_VIEW)),
    }
}

/// The all-ones mask of an element's width.
const fn mask(kind: ElemKind) -> u64 {
    u64::MAX >> (64 - kind.width() * 8)
}

/// A sequentially consistent operation on integer elements; passed directly by traces.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum AtomicOp {
    /// Read the element.
    Load,
    /// Store the operand.
    Store,
    /// Fetch and add.
    Add,
    /// Fetch and subtract.
    Sub,
    /// Fetch and bitwise AND.
    And,
    /// Fetch and bitwise OR.
    Or,
    /// Fetch and bitwise XOR.
    Xor,
    /// Replace the value and return the old one.
    Exchange,
    /// Replace only when the old value matches the expected bits.
    CompareExchange,
}

impl AtomicOp {
    /// Decode the operation constant passed by the recorder.
    #[inline]
    pub const fn from_raw(op: i64) -> Self {
        const OPS: [AtomicOp; 9] = [
            AtomicOp::Load, AtomicOp::Store, AtomicOp::Add, AtomicOp::Sub, AtomicOp::And,
            AtomicOp::Or, AtomicOp::Xor, AtomicOp::Exchange, AtomicOp::CompareExchange,
        ];
        OPS[op as usize]
    }
}

macro_rules! step {
    ($atomic:ty, $at:expr, $op:expr, $operand:expr, $replacement:expr) => {{
        // SAFETY: `atomic_step` checked alignment and the caller proved bounds and access.
        let cell = unsafe { <$atomic>::from_ptr($at.cast()) };
        let operand = $operand as _;
        u64::from(match $op {
            AtomicOp::Load => cell.load(Ordering::SeqCst),
            AtomicOp::Store => {
                cell.store(operand, Ordering::SeqCst);
                0
            }
            AtomicOp::Add => cell.fetch_add(operand, Ordering::SeqCst),
            AtomicOp::Sub => cell.fetch_sub(operand, Ordering::SeqCst),
            AtomicOp::And => cell.fetch_and(operand, Ordering::SeqCst),
            AtomicOp::Or => cell.fetch_or(operand, Ordering::SeqCst),
            AtomicOp::Xor => cell.fetch_xor(operand, Ordering::SeqCst),
            AtomicOp::Exchange => cell.swap(operand, Ordering::SeqCst),
            AtomicOp::CompareExchange => cell
                .compare_exchange(operand, $replacement as _, Ordering::SeqCst, Ordering::SeqCst)
                .unwrap_or_else(|old| old),
        })
    }};
}

/// Performs one sequentially consistent operation on the addressed element, returning old
/// bits except for `Store` (which returns zero).
///
/// # Safety
/// `at` addresses `kind.width()` live bytes, writable unless `op` is `Load`. Unaligned
/// elements must be private to this agent, as in foreign-backed `ArrayBuffer`s.
#[inline]
unsafe fn atomic_step(at: *mut u8, kind: ElemKind, op: AtomicOp, operand: u64, replacement: u64) -> u64 {
    let width = kind.width();
    if at.addr() & (width - 1) != 0 {
        // SAFETY: the caller proved these bytes are live and not shared.
        return unsafe { unaligned_step(at, kind, op, operand, replacement) };
    }
    match width {
        1 => step!(AtomicU8, at, op, operand, replacement),
        2 => step!(AtomicU16, at, op, operand, replacement),
        4 => step!(AtomicU32, at, op, operand, replacement),
        _ => step!(AtomicU64, at, op, operand, replacement),
    }
}

/// The equivalent operation on unaligned bytes, which cannot belong to a shared buffer.
///
/// # Safety
/// As for `atomic_step`; no other agent can access these bytes.
#[cold]
unsafe fn unaligned_step(at: *mut u8, kind: ElemKind, op: AtomicOp, operand: u64, replacement: u64) -> u64 {
    let width = kind.width();
    if op == AtomicOp::Store {
        // SAFETY: the caller proved these bytes are live and writable.
        unsafe { element::store(at, width, operand) };
        return 0;
    }
    // SAFETY: the caller proved these bytes are live.
    let old = unsafe { element::load(at, width) };
    let new = match op {
        AtomicOp::Add => old.wrapping_add(operand),
        AtomicOp::Sub => old.wrapping_sub(operand),
        AtomicOp::And => old & operand,
        AtomicOp::Or => old | operand,
        AtomicOp::Xor => old ^ operand,
        AtomicOp::Exchange => operand,
        AtomicOp::CompareExchange if old == (operand & mask(kind)) => replacement,
        _ => return old,
    };
    // SAFETY: only write operations reach this point.
    unsafe { element::store(at, width, new) };
    old
}

/// A compiled BigInt atomics read or RMW returning the old element as a fresh BigInt.
///
/// # Safety
/// As for `atomic_step`; `kind` is a BigInt kind and each operand used by `op` is a JS BigInt.
#[inline]
pub unsafe fn atomic_bigint(
    rt: &mut Rt,
    at: *mut u8,
    kind: ElemKind,
    op: AtomicOp,
    operand: Value,
    replacement: Value,
) -> PyResult<Value> {
    let bits = if op == AtomicOp::Load { 0 } else { int::js_low_word(operand).expect("guarded BigInt") };
    let replacement = if op == AtomicOp::CompareExchange { int::js_low_word(replacement).expect("guarded BigInt") } else { 0 };
    // SAFETY: caller contract; the result allocates only after the hardware access finishes.
    let old = unsafe { atomic_step(at, kind, op, bits, replacement) };
    element::decode(rt, kind, old)
}

/// A compiled store of the low 64 bits of a BigInt; the trace returns the original value.
///
/// # Safety
/// As for `atomic_step`; `kind` is a BigInt kind and `value` is a JS BigInt.
#[inline]
pub unsafe fn atomic_bigint_store(at: *mut u8, kind: ElemKind, value: Value) {
    let bits = int::js_low_word(value).expect("guarded BigInt");
    // SAFETY: caller contract.
    unsafe { atomic_step(at, kind, AtomicOp::Store, bits, 0) };
}

/// The element bits of a native operand, converting it before the backing span is rechecked.
fn operand_bits(rt: &mut Rt, kind: ElemKind, value: Value) -> PyResult<u64> {
    if kind.is_bigint() {
        return element::to_bigint64(rt, value);
    }
    if value.is_int() {
        return Ok(element::from_int(kind, value.as_int()));
    }
    Ok(element::from_number(kind, to_integer_or_infinity(rt, value)?))
}

fn read_modify_write(rt: &mut Rt, args: &[Value], op: AtomicOp, method: &str) -> PyResult<Value> {
    let target = arg(args, 0);
    let (array, count) = validate(rt, &target, false, Access::Write, method)?;
    let kind = array.kind();
    let index = access_index(rt, count, arg(args, 1))?;
    let operand = operand_bits(rt, kind, arg(args, 2))?;
    let replacement = if op == AtomicOp::CompareExchange { operand_bits(rt, kind, arg(args, 3))? } else { 0 };
    let at = element_at(rt, array, index)?;
    // SAFETY: `element_at` checked the element lies inside the live, writable span.
    let old = unsafe { atomic_step(at, kind, op, operand, replacement) };
    element::decode(rt, kind, old)
}

fn add(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    read_modify_write(rt, args, AtomicOp::Add, "add")
}

fn sub(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    read_modify_write(rt, args, AtomicOp::Sub, "sub")
}

fn and(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    read_modify_write(rt, args, AtomicOp::And, "and")
}

fn or(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    read_modify_write(rt, args, AtomicOp::Or, "or")
}

fn xor(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    read_modify_write(rt, args, AtomicOp::Xor, "xor")
}

fn exchange(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    read_modify_write(rt, args, AtomicOp::Exchange, "exchange")
}

fn compare_exchange(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    read_modify_write(rt, args, AtomicOp::CompareExchange, "compareExchange")
}

fn load(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = arg(args, 0);
    let (array, count) = validate(rt, &target, false, Access::Read, "load")?;
    let index = access_index(rt, count, arg(args, 1))?;
    let at = element_at(rt, array, index)?;
    let kind = array.kind();
    // SAFETY: `element_at` checked the element lies inside the live span.
    let bits = unsafe { atomic_step(at, kind, AtomicOp::Load, 0, 0) };
    element::decode(rt, kind, bits)
}

/// `store(ta, index, value)`: the converted value (not the stored, wrapped bits).
fn store(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = arg(args, 0);
    let (array, count) = validate(rt, &target, false, Access::Write, "store")?;
    let kind = array.kind();
    let index = access_index(rt, count, arg(args, 1))?;
    let operand = arg(args, 2);
    let (bits, value) = if kind.is_bigint() {
        let value = bigint::to_bigint(rt, operand)?;
        (int::js_low_word(value).expect("converted BigInt"), value)
    } else if operand.is_int() {
        (operand.as_int() as u64, operand)
    } else {
        let integer = to_integer_or_infinity(rt, operand)?;
        let value = if integer.abs() < 9_007_199_254_740_992.0 { int_value(integer as i64) } else { float_value(integer) };
        (element::from_number(kind, integer), value)
    };
    let at = element_at(rt, array, index)?;
    // SAFETY: `element_at` checked the element lies inside the live, writable span.
    unsafe { atomic_step(at, kind, AtomicOp::Store, bits, 0) };
    Ok(value)
}

fn is_lock_free(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let size = to_integer_or_infinity(rt, arg(args, 0))?;
    Ok(Value::from_bool(matches!(size as i64, 1 | 2 | 4 | 8) && size.fract() == 0.0))
}

/// A suspended `Atomics.wait`.
struct Waiter {
    /// Set by `notify` once it removed the waiter from the list.
    woken: Mutex<bool>,
    wake: Condvar,
}

impl Waiter {
    /// Sleeps until woken or `until`; whether it was woken.
    fn sleep(&self, until: Instant) -> bool {
        let mut woken = self.woken.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if *woken {
                return true;
            }
            let now = Instant::now();
            if now >= until {
                return false;
            }
            woken = self.wake.wait_timeout(woken, until - now).unwrap_or_else(PoisonError::into_inner).0;
        }
    }
}

/// Every suspended `wait` of the process with its element address, in arrival order
/// (ECMAScript's WaiterList of each address, merged).
static WAITERS: Mutex<Vec<(usize, Arc<Waiter>)>> = Mutex::new(Vec::new());

fn waiters() -> MutexGuard<'static, Vec<(usize, Arc<Waiter>)>> {
    WAITERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Removes `waiter` from the list; false when a `notify` removed it first.
fn withdraw(waiter: &Arc<Waiter>) -> bool {
    let mut list = waiters();
    match list.iter().position(|(_, entry)| Arc::ptr_eq(entry, waiter)) {
        Some(position) => {
            list.remove(position);
            true
        }
        None => false,
    }
}

/// How long one sleep of a `wait` lasts before it services its thread's polls.
const POLL_SLICE: Duration = Duration::from_millis(100);

/// `wait(ta, index, value, timeout)` on a `SharedArrayBuffer`-backed `Int32Array` or
/// `BigInt64Array`: `"not-equal"`, `"ok"` once a `notify` woke it, or `"timed-out"`.
fn wait(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = arg(args, 0);
    let (array, count) = validate(rt, &target, true, Access::Read, "wait")?;
    let kind = array.kind();
    let shared = super::array_buffer(&array.published_buffer()).is_some_and(super::JsArrayBuffer::is_shared);
    if !shared {
        return Err(type_error(rt, "Atomics.wait: the typed array is not backed by a SharedArrayBuffer"));
    }
    let index = access_index(rt, count, arg(args, 1))?;
    let expected = operand_bits(rt, kind, arg(args, 2))? & mask(kind);
    let timeout = arg(args, 3);
    let timeout = if timeout.is_undefined() { f64::INFINITY } else { js_to_number(rt, timeout)? };
    let timeout = if timeout.is_nan() { f64::INFINITY } else { timeout.max(0.0) };
    let at = element_at(rt, array, index)?;
    if cfg!(target_os = "emscripten") {
        // SAFETY: as in the native wait below; no other agent shares browser storage.
        let current = unsafe { atomic_step(at, kind, AtomicOp::Load, 0, 0) };
        return if current != expected {
            new_str(rt, "not-equal")
        } else if timeout == 0.0 {
            new_str(rt, "timed-out")
        } else {
            Err(type_error(rt, "Atomics.wait: blocking waits are unavailable in the browser"))
        };
    }
    let deadline = if timeout.is_infinite() {
        None
    } else {
        Instant::now().checked_add(Duration::from_secs_f64(timeout / 1000.0))
    };
    let waiter = Arc::new(Waiter { woken: Mutex::new(false), wake: Condvar::new() });
    {
        let mut list = waiters();
        // SAFETY: `element_at` checked the element lies inside the live span; the store
        // keeps it there.
        let current = unsafe { atomic_step(at, kind, AtomicOp::Load, 0, 0) };
        if current != expected {
            drop(list);
            return new_str(rt, "not-equal");
        }
        list.push((at.addr(), Arc::clone(&waiter)));
    }
    let vm = vm_of(rt);
    loop {
        let now = Instant::now();
        let until = deadline.map_or(now + POLL_SLICE, |deadline| deadline.min(now + POLL_SLICE));
        let sleeper = Arc::clone(&waiter);
        if vm.allow_threads(move || sleeper.sleep(until)) {
            return new_str(&mut vm.rt, "ok");
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            let outcome = if withdraw(&waiter) { "timed-out" } else { "ok" };
            return new_str(&mut vm.rt, outcome);
        }
        if let Err(raised) = vm.service_poll() {
            withdraw(&waiter);
            return Err(raised);
        }
    }
}

/// `notify(ta, index, count)`: wakes up to `count` (default all) waiters of the element, in
/// the order they began waiting; how many it woke (0 for a non-shared buffer).
fn notify(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = arg(args, 0);
    let (array, length) = validate(rt, &target, true, Access::Read, "notify")?;
    let index = access_index(rt, length, arg(args, 1))?;
    let count = arg(args, 2);
    let count = if count.is_undefined() { f64::INFINITY } else { to_integer_or_infinity(rt, count)?.max(0.0) };
    let at = element_at(rt, array, index)?;
    let shared = super::array_buffer(&array.published_buffer()).is_some_and(super::JsArrayBuffer::is_shared);
    if !shared {
        return Ok(int_value(0));
    }
    let mut woken = 0_i64;
    let mut list = waiters();
    let mut position = 0;
    while position < list.len() && (woken as f64) < count {
        if list[position].0 != at.addr() {
            position += 1;
            continue;
        }
        let (_, waiter) = list.remove(position);
        *waiter.woken.lock().unwrap_or_else(PoisonError::into_inner) = true;
        waiter.wake.notify_one();
        woken += 1;
    }
    drop(list);
    Ok(int_value(woken))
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
