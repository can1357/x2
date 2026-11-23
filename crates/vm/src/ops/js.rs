//! `JavaScript` / `TypeScript` handler bodies: `JS_BINOP`, `JS_BINOP_K`, `JS_UNARY`,
//! `JS_BR_TRUTHY`, `JS_BR_CMP`, `JS_GET_PROP`, `JS_SET_PROP`, `JS_LOAD_METHOD`,
//! `JS_GET_ELEM`, `JS_SET_ELEM` and `JS_BUILD_OBJECT`.
//!
//! Operators and lookups try inline fast paths on immediates and exact containers (numbers as
//! immediate ints or floats, exact `dict` objects, exact `list` arrays, exact `str`
//! strings) and otherwise call [`crate::js_runtime`] through `slow!`. Nothing here touches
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

use abi::{Ctl, Op, St, Thread, Value};
use compiler::CodeFlags;
use compiler::opflags::{
    JS_OP_ADD, JS_OP_AEQ, JS_OP_ANE, JS_OP_BITAND, JS_OP_BITOR, JS_OP_BITXOR, JS_OP_DIV,
    JS_OP_GE, JS_OP_GT, JS_OP_LE, JS_OP_LT, JS_OP_MOD, JS_OP_MUL, JS_OP_SEQ, JS_OP_SHL,
    JS_OP_SHR, JS_OP_SNE, JS_OP_SUB, JS_OP_USHR, JS_UNARY_BITNOT, JS_UNARY_BOOL, JS_UNARY_NEG,
    JS_UNARY_NOT, JS_UNARY_POS,
};
use objects::attrs::{LoadPlan, MethodPlan, ShadowCheck, StorePlan};
use objects::dict::{self, Dict, FrozenDict};
use objects::instance::Instance;
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Exc, Gc, Rt, Slot, Type, attrs, instance, to_abi, unit_to_abi};

use super::items_cached::watched_store;
use crate::code::{AttrCache, Code, attr_site, running_code};
use crate::function::Function;
use crate::generator::AnyGen;
use crate::js_runtime;
use crate::operand::Operands;
use crate::slow::{branch, generic, slow};
use crate::state::VmThread;

/// `AttrCache::index` sentinel for a class/method plan without a `NoDict` shadow check.
const NO_DICT_FIELD: u32 = u32::MAX;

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

/// Reads the current receiver's value, caching the entry index (never its address or value).
#[inline]
fn own_property(map: Gc<Dict>, key: Gc<Str>, site: &mut AttrCache) -> Option<Value> {
    let shape = u32::from(map.shape.get());
    if shape == 0 {
        return dict::get_str(map, key);
    }
    let index = if site.form == Op::JS_GET_PROP as u8 && site.aux_version == shape {
        site.index
    } else {
        let index = dict::str_entry_index(map, key)?;
        site.type_version = 0;
        site.cached = Value::NONE;
        site.form = Op::JS_GET_PROP as u8;
        site.aux_version = shape;
        site.index = index;
        index
    };
    // SAFETY: site.name is immutable; a nonzero shape pins its entry index across receivers.
    Some(unsafe { dict::value_at(map, index) })
}

/// `object.name` decided without running anything: an own key of an exact `dict`, the
/// `length` of an exact `list` or `str`.
#[inline(always)]
fn fast_get_prop(object: Value, site: &mut AttrCache) -> Option<Value> {
    let name = Gc::<Str>::exact(site.name)?;
    if let Some(map) = Gc::<Dict>::exact(object) {
        return own_property(map, name, site);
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

/// Whether `object` resolves `JS_GET_PROP` / `JS_SET_PROP` through Python's attribute protocol
/// rather than JS dict, list, str, primitive or generator-prototype paths.
#[inline(always)]
fn js_py_instance(object: Value) -> bool {
    object.is_heap()
        && !object.is_str()
        && !object.is_bigint()
        && Gc::<Dict>::downcast(object).is_none()
        && Gc::<List>::exact(object).is_none()
        && AnyGen::downcast(object).is_none()
}

/// Whether `JS_LOAD_METHOD` consults `Function.prototype` before Python attributes for `object`.
#[inline(always)]
fn js_checks_function_proto(rt: &Rt, object: Value) -> bool {
    Gc::<Type>::downcast(object).is_none()
        && (object.is_func()
            || objects::descr::native_def(object).is_some()
            || Gc::<objects::descr::BoundMethod>::downcast(object).is_some()
            || rt.type_of(object).slot(Slot::Call).is_some())
}

/// Populates `site` with a monomorphic `Instance` inline-value load plan after a successful
/// `JS_GET_PROP` on a non-container heap object. Keeps the opcode byte `JS_GET_PROP`.
unsafe fn cache_get_prop(rt: &mut Rt, site: *mut AttrCache, object: Value, name: Value) {
    if !js_py_instance(object) {
        return;
    }
    let plan = match attrs::probe_load(rt, object, name) {
        Ok(plan) => plan,
        Err(_) => {
            rt.clear_exception();
            return;
        }
    };
    if let LoadPlan::InlineValue {
        type_version,
        index,
    } = plan
        && type_version != 0
    {
        // SAFETY: `site` is a live record of the running code; no Python runs here.
        unsafe {
            (*site).index = index;
            (*site).aux_version = 0;
            (*site).form = Op::LOAD_ATTR_DICT as u8;
            (*site).type_version = type_version;
        }
    }
}

/// Populates `site` with a monomorphic `Instance` inline-value store plan after a successful
/// `JS_SET_PROP` on a non-container heap object. Keeps the opcode byte `JS_SET_PROP`.
unsafe fn cache_set_prop(rt: &mut Rt, site: *mut AttrCache, object: Value, name: Value) {
    if !js_py_instance(object) {
        return;
    }
    let plan = match attrs::probe_store(rt, object, name) {
        Ok(plan) => plan,
        Err(_) => {
            rt.clear_exception();
            return;
        }
    };
    if let StorePlan::InlineValue {
        type_version,
        index,
    } = plan
        && type_version != 0
    {
        // SAFETY: `site` is a live record of the running code; no Python runs here.
        unsafe {
            (*site).index = index;
            (*site).aux_version = 0;
            (*site).form = Op::STORE_ATTR_DICT as u8;
            (*site).type_version = type_version;
        }
    }
}

/// Populates `site` with a monomorphic `Instance` method plan after a successful
/// `JS_LOAD_METHOD` on a non-callable class instance. Keeps the opcode byte `JS_LOAD_METHOD`.
unsafe fn cache_load_method(
    rt: &mut Rt,
    owner: Gc<Code>,
    site: *mut AttrCache,
    object: Value,
    name: Value,
) {
    if !js_py_instance(object) || js_checks_function_proto(rt, object) {
        return;
    }
    let plan = match attrs::probe_method(rt, object, name) {
        Ok(plan) => plan,
        Err(_) => {
            rt.clear_exception();
            return;
        }
    };
    if let MethodPlan::Method {
        type_version,
        function,
        shadow,
    } = plan
        && type_version != 0
        && Gc::<Function>::exact(function).is_some()
        && attrs::method_hit(rt, object, type_version, shadow)
    {
        let shadow_field = match shadow {
            ShadowCheck::None => NO_DICT_FIELD,
            ShadowCheck::NoDict { field } => field,
        };
        // SAFETY: `site` belongs to `owner`; `cached` is untraced while guarded by `type_version`,
        // and the barrier notifies the collector of the new reference in `owner`'s table.
        unsafe {
            (*site).index = shadow_field;
            (*site).aux_version = 0;
            (*site).cached = function;
            (*site).form = Op::LOAD_METHOD_FUNC as u8;
            (*site).type_version = type_version;
        }
        if objects::object_of(function).is_some() {
            rt.barrier(owner);
        }
    }
}

/// Slow path of `JS_GET_PROP`.
///
/// # Safety
/// As [`binop_slow`]; `site` is this instruction's live attribute site.
#[cold]
#[inline(never)]
unsafe extern "C" fn get_prop_slow(
    th: *mut Thread,
    site: *mut AttrCache,
    object: Value,
    name: Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    let result = js_runtime::js_get_prop_slow(vm, object, name);
    if result.is_ok() {
        // SAFETY: `site` is live and belongs to the running code.
        unsafe { cache_get_prop(&mut vm.rt, site, object, name) };
    }
    to_abi(result)
}

/// Slow path of `JS_SET_PROP`.
///
/// # Safety
/// As [`binop_slow`]; `site` is this instruction's live attribute site.
#[cold]
#[inline(never)]
unsafe extern "C" fn set_prop_slow(
    th: *mut Thread,
    site: *mut AttrCache,
    object: Value,
    name: Value,
    value: Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    let result = js_runtime::js_set_prop_slow(vm, object, name, value);
    if result.is_ok() {
        // SAFETY: `site` is live and belongs to the running code.
        unsafe { cache_set_prop(&mut vm.rt, site, object, name) };
    }
    unit_to_abi(result)
}

/// Slow path of `JS_LOAD_METHOD`: returns the callable and writes the receiver (or
/// `NO_SELF`) to `receiver` only on success.
///
/// # Safety
/// As [`binop_slow`]; `owner` roots `site`, and `receiver` is the verified `R[A+2]` slot.
#[cold]
#[inline(never)]
unsafe extern "C" fn load_method_slow(
    th: *mut Thread,
    owner: Gc<Code>,
    site: *mut AttrCache,
    object: Value,
    name: Value,
    receiver: *mut Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    let result = js_runtime::js_load_method_slow(vm, object, name);
    if result.is_ok() {
        // SAFETY: `owner` roots `site`.
        unsafe { cache_load_method(&mut vm.rt, owner, site, object, name) };
    }
    to_abi(result.map(|(callable, self_value)| {
        // SAFETY: verified output slot, written after the lookup succeeded.
        unsafe { receiver.write(self_value) };
        callable
    }))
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

/// `JS_BUILD_OBJECT A, B, C + X:K`: instantiate the literal layout with C fresh field values.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_BUILD_OBJECT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: X indexes the verified constant pool.
    let template = unsafe {
        let index = st.fetch().bits() as usize;
        st.k(index)
    };
    let items = st.base.wrapping_add(o.b());
    let result = slow!(st, o, build_object(st.th, template, items, o.c()));
    // SAFETY: A is a verified destination, written only after construction succeeds.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// # Safety
/// The published frame roots `template` and the `count` readable slots at `items`.
unsafe extern "C" fn build_object(
    th: *mut Thread,
    template: Value,
    items: *const Value,
    count: usize,
) -> u64 {
    // SAFETY: slow! published the thread; the verified window stays live through allocation.
    let (rt, values) = unsafe { (Rt::from_thread(th), core::slice::from_raw_parts(items, count)) };
    let Some(shape) = Gc::<FrozenDict>::downcast(template) else {
        return to_abi(Err(rt.raise(Exc::SystemError, "invalid object literal template")));
    };
    to_abi(dict::from_literal_template(rt, shape, values))
}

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
    // SAFETY: verified operands and live attribute site.
    let (object, site) = unsafe { (st.r(o.b()), attr_site(st, o.c())) };
    // Monomorphic inline-value hit for class instances (type version uniquely pins the class).
    // SAFETY: `site` is live and `st.th` owns the runtime.
    let (version, index, form, name) =
        unsafe { ((*site).type_version, (*site).index, (*site).form, (*site).name) };
    if version != 0
        && form == Op::LOAD_ATTR_DICT as u8
        // SAFETY: `st.th` is the running thread; reading type version allocates nothing.
        && unsafe { Rt::type_of_thread(st.th, object) }.version.get() == version
        // SAFETY: matched an inline-values plan's type version: an `Instance`.
        && let Some(value) = unsafe { instance::inline_value_unchecked(object, index) }
    {
        // SAFETY: verified destination register.
        unsafe { st.w(o.a(), value) };
        return Ctl::Next;
    }
    // SAFETY: the site belongs to this instruction; the probe cannot run Python or collect.
    let value = if let Some(value) = fast_get_prop(object, unsafe { &mut *site }) {
        value
    } else {
        slow!(st, o, get_prop_slow(st.th, site, object, name))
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
    // SAFETY: verified operands and live attribute site.
    let (value, object, site) = unsafe { (st.r(o.a()), st.r(o.b()), attr_site(st, o.c())) };
    // SAFETY: `site` is live; copy fields by value.
    let (version, index, form, name) =
        unsafe { ((*site).type_version, (*site).index, (*site).form, (*site).name) };
    if version != 0
        && form == Op::STORE_ATTR_DICT as u8
        // SAFETY: `st.th` is the running thread.
        && unsafe { Rt::type_of_thread(st.th, object) }.version.get() == version
    {
        if let Some(owner) = objects::object_of(object)
            && watched_store(owner, value)
        {
            generic!(st, o);
        }
        let stored = if o.fast() {
            // SAFETY: matched inline-values plan's type version and tested unwatched above.
            unsafe { instance::set_inline_value_unwatched(object, index, value) }
        } else {
            // SAFETY: matched inline-values plan's type version; `st.th` owns the runtime.
            unsafe {
                instance::set_inline_value_unchecked(
                    Rt::from_thread_ref(st.th),
                    object,
                    index,
                    value,
                )
            }
        };
        if stored {
            return Ctl::Next;
        }
    }
    let _ = slow!(st, o, set_prop_slow(st.th, site, object, name, value));
    Ctl::Next
}

/// `JS_LOAD_METHOD A, B, C`: `R[A]` = the callable `R[B].name`, `R[A+2]` = its receiver or
/// `NO_SELF` (module docs).
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_LOAD_METHOD(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands and live attribute site.
    let (object, site) = unsafe { (st.r(o.b()), attr_site(st, o.c())) };
    // Monomorphic class-method hit: type version pins the class and method; shadow check
    // guarantees the instance has not materialised a dict shadowing the method.
    // SAFETY: `site` is live; copy plain fields before use.
    let (version, shadow_field, form, name) =
        unsafe { ((*site).type_version, (*site).index, (*site).form, (*site).name) };
    if version != 0
        && form == Op::LOAD_METHOD_FUNC as u8
        // SAFETY: `st.th` is the running thread.
        && unsafe { Rt::type_of_thread(st.th, object) }.version.get() == version
    {
        let unshadowed = if shadow_field == NO_DICT_FIELD {
            true
        } else if let Some(inst) = Gc::<Instance>::downcast(object)
            && shadow_field < u32::from(inst.ty().layout().fields)
        {
            // SAFETY: `Instance` whose layout has `shadow_field`.
            unsafe { instance::field_unchecked(object, shadow_field) }.is_unbound()
        } else {
            false
        };
        if unshadowed {
            // SAFETY: type version matched, so `cached` is live; A and A+2 are verified outputs.
            unsafe {
                let callable = (*site).cached;
                st.w(o.a() + 2, object);
                st.w(o.a(), callable);
            }
            return Ctl::Next;
        }
    }
    let own = match (Gc::<Dict>::exact(object), Gc::<Str>::exact(name)) {
        // SAFETY: `site` is live and the probe makes no calls into Python.
        (Some(map), Some(key)) => own_property(map, key, unsafe { &mut *site }),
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
    // SAFETY: running frame's header holds its live code object.
    let owner = unsafe { running_code(st) };
    let callable = slow!(st, o, load_method_slow(st.th, owner, site, object, name, receiver));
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
