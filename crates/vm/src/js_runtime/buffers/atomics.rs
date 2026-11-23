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
//! argument. Arguments are converted first; the span is looked up afterwards (a conversion
//! may detach or shrink the buffer, which is then a `TypeError`).

use core::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use abi::Value;
use objects::dict::{self, Dict};
use objects::{Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet};

use super::element::{self, ElemKind, float_value, to_index, to_integer_or_infinity};
use super::{JsTypedArray, typed_array};
use crate::js_runtime::ops_helpers::js_to_number;
use crate::js_runtime::{add_natives, arg, int_value, new_str, put, range_error, type_error, vm_of};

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

/// One sequentially consistent atomic step on the element at `at`: `f` gets the old bits
/// and returns the bits to store (`None`: store nothing); returns the old bits.
macro_rules! cas_loop {
    ($ty:ty, $atomic:ty, $at:expr, $f:expr) => {{
        // SAFETY: caller contract of `update`: `at` is aligned, live and writable.
        let cell = unsafe { <$atomic>::from_ptr($at.cast::<$ty>()) };
        let mut old = cell.load(Ordering::SeqCst);
        loop {
            let Some(new) = $f(u64::from(old)) else { break u64::from(old) };
            match cell.compare_exchange_weak(old, new as $ty, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => break u64::from(old),
                Err(current) => old = current,
            }
        }
    }};
}

/// Whether the element at `at` is aligned for the hardware atomics of its width.
fn aligned(at: *mut u8, width: usize) -> bool {
    at.addr() % width == 0
}

/// Reads the element at `at` and stores `f(old)` unless it is `None`, as one atomic step;
/// the old bits.
///
/// # Safety
/// `at` addresses `width` live bytes; writable unless `f` always returns `None`.
unsafe fn update(at: *mut u8, width: usize, f: impl Fn(u64) -> Option<u64>) -> u64 {
    if !aligned(at, width) {
        // Unaligned elements only exist in owned `ArrayBuffer`s, which one agent reaches.
        // SAFETY: caller contract.
        let old = unsafe { element::load(at, width) };
        if let Some(new) = f(old) {
            // SAFETY: caller contract.
            unsafe { element::store(at, width, new) };
        }
        return old;
    }
    match width {
        1 => cas_loop!(u8, AtomicU8, at, f),
        2 => cas_loop!(u16, AtomicU16, at, f),
        4 => cas_loop!(u32, AtomicU32, at, f),
        _ => cas_loop!(u64, AtomicU64, at, f),
    }
}

/// A sequentially consistent load of the element at `at`.
///
/// # Safety
/// `at` addresses `width` live bytes.
unsafe fn atomic_load(at: *mut u8, width: usize) -> u64 {
    if !aligned(at, width) {
        // SAFETY: caller contract.
        return unsafe { element::load(at, width) };
    }
    // SAFETY: caller contract; aligned for the type.
    unsafe {
        match width {
            1 => u64::from(AtomicU8::from_ptr(at).load(Ordering::SeqCst)),
            2 => u64::from(AtomicU16::from_ptr(at.cast()).load(Ordering::SeqCst)),
            4 => u64::from(AtomicU32::from_ptr(at.cast()).load(Ordering::SeqCst)),
            _ => AtomicU64::from_ptr(at.cast()).load(Ordering::SeqCst),
        }
    }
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
    let width = mask(kind);
    // SAFETY: `element_at` checked the element lies inside the live, writable span; nothing
    // runs guest code until the store.
    let old = unsafe {
        update(at, kind.width(), |old| {
            Some(
                match op {
                    Op::Add => old.wrapping_add(bits),
                    Op::Sub => old.wrapping_sub(bits),
                    Op::And => old & bits,
                    Op::Or => old | bits,
                    Op::Xor => old ^ bits,
                    Op::Exchange => bits,
                } & width,
            )
        })
    } & width;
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
    let width = mask(kind);
    // SAFETY: `element_at` checked the element lies inside the live, writable span.
    let old = unsafe { update(at, kind.width(), |old| (old & width == expected).then_some(replacement)) } & width;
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
    let bits = unsafe { atomic_load(at, kind.width()) };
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
    unsafe { update(at, kind.width(), |_| Some(bits)) };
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
    if cfg!(target_os = "emscripten") {
        // SAFETY: as in the native wait below; no other agent shares browser storage.
        let current = (unsafe { atomic_load(at, kind.width()) }) & mask(kind);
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
        let current = unsafe { atomic_load(at, kind.width()) } & mask(kind);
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
    validate(rt, &target, true, Access::Read, "notify")?;
    let array = typed_array(&target).expect("validated typed array");
    let index = access_index(rt, array, arg(args, 1))?;
    let count = arg(args, 2);
    let count = if count.is_undefined() { f64::INFINITY } else { to_integer_or_infinity(rt, count)?.max(0.0) };
    let at = element_at(rt, array, index)?;
    let shared = super::array_buffer(&array.buffer()).is_some_and(super::JsArrayBuffer::is_shared);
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
