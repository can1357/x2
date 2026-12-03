//! `JavaScript` / `TypeScript` handler bodies: `JS_BINOP`, `JS_BINOP_K`, `JS_UNARY`,
//! `JS_BR_TRUTHY`, `JS_BR_CMP`, `JS_GET_PROP`, `JS_SET_PROP`, `JS_LOAD_METHOD`,
//! `JS_GET_ELEM` and `JS_SET_ELEM`.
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
//! - a method descriptor (native ones included) found on the type of an object whose lookup
//!   is Python's ([`js_runtime::uses_python_methods`]) gets the object as receiver, with no
//!   bound method, as Python's `LOAD_METHOD` stages it;
//! - prototype and class methods and those descriptors use guarded entries when possible. On
//!   a miss [`js_runtime::js_load_method_slow`] follows the full JS/Python lookup protocols.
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

#[cfg(not(target_family = "wasm"))]
use abi::Ins;
use abi::{Ctl, Op, St, Thread, Value};
use compiler::opflags::{
    JS_BINOP_K_LEFT, JS_BR_CMP_CONST, JS_BR_CMP_CONST_LEFT, JS_BR_CMP_MAX, JS_BR_CMP_SENSE_BIT,
    JS_OP_ADD, JS_OP_AEQ, JS_OP_ANE, JS_OP_BITAND, JS_OP_BITOR, JS_OP_BITXOR, JS_OP_DIV, JS_OP_GE,
    JS_OP_GT, JS_OP_IN, JS_OP_LE, JS_OP_LT, JS_OP_MOD, JS_OP_MUL, JS_OP_PREPARE_KEY, JS_OP_SEQ, JS_OP_SHL,
    JS_OP_SHR, JS_OP_SNE, JS_OP_SUB, JS_OP_USHR, JS_UNARY_BITNOT, JS_UNARY_BOOL, JS_UNARY_DEC,
    JS_UNARY_INC, JS_UNARY_NEG, JS_UNARY_NOT, JS_UNARY_POS, JS_UNARY_SLOPPY_THIS, JS_UNARY_TONUMERIC, JS_UNARY_TOSTRING,
};
use objects::dict::{self, Dict};
use objects::int;
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Gc, Rt, to_abi, unit_to_abi};

use super::js_cache::{self, BinaryAction};
use crate::code::{
    AttrCache, Code, ItemCache, JsBinSite, attr_site, item_site, js_bin_site, running_code,
};
use crate::frame::{self, AfterCall};
use crate::js_runtime;
use crate::operand::Operands;
use crate::quicken::{self, SPECIALISED};
use crate::slow::{branch, generic, slow};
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
    if op == JS_OP_MOD {
        return Some(Value::from_f64(a % b));
    }
    float_binop_no_rem(op, a, b)
}

/// [`float_binop`] without the remainder, whose `fmod` call would give a handler inlining it
/// a stack frame: `None` for `%`.
#[inline(always)]
fn float_binop_no_rem(op: u32, a: f64, b: f64) -> Option<Value> {
    let int32_of = js_runtime::js_to_int32_f64;
    Some(match op {
        JS_OP_ADD => Value::from_f64(a + b),
        JS_OP_SUB => Value::from_f64(a - b),
        JS_OP_MUL => Value::from_f64(a * b),
        JS_OP_DIV => Value::from_f64(a / b),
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

/// The numeric action deliberately excludes the coercion and nonnumeric equality paths.
#[inline(always)]
fn fast_numbers(op: u32, x: Value, y: Value) -> Option<Value> {
    if x.is_int() && y.is_int() {
        int_binop(op, x, y)
    } else {
        float_binop(op, number(x)?, number(y)?)
    }
}

/// `x === y` for two values that are not both numbers, decided without a call. `None`
/// when long strings, two big ints or two `BigInt`s need their contents compared: every
/// other pair is equal only when identical.
#[inline(always)]
fn leaf_strict_eq(x: Value, y: Value) -> Option<bool> {
    if x == y {
        Some(true)
    } else if let (Some(a), Some(b)) = (Gc::<Str>::exact(x), Gc::<Str>::exact(y)) {
        leaf_str_eq(a, b)
    } else if (x.is_bigint() && y.is_bigint())
        || (int::js_object(x).is_some() && int::js_object(y).is_some())
    {
        None
    } else {
        Some(false)
    }
}

/// Whether two distinct strs are equal, decided without a call: two interned strs differ, so
/// do strs of different lengths; others of at most 16 bytes compare their units
/// ([`string::eq_short`]). `None` for longer strs of one length.
#[inline(always)]
fn leaf_str_eq(a: Gc<Str>, b: Gc<Str>) -> Option<bool> {
    if (string::is_interned(a) && string::is_interned(b)) || string::len(a) != string::len(b) {
        return Some(false);
    }
    string::eq_short(a, b)
}

/// `op` decided without running anything or allocating: numbers, and strict
/// (in)equality of any two values. `None` means "ask the slow path".
#[inline(always)]
pub fn fast_binop(op: u32, x: Value, y: Value) -> Option<Value> {
    if x.is_int() && y.is_int() {
        return int_binop(op, x, y);
    }
    if let (Some(a), Some(b)) = (number(x), number(y)) {
        return float_binop(op, a, b);
    }
    match op {
        JS_OP_SEQ => Some(Value::from_bool(js_runtime::js_strict_eq(x, y))),
        JS_OP_SNE => Some(Value::from_bool(!js_runtime::js_strict_eq(x, y))),
        JS_OP_AEQ | JS_OP_ANE => {
            let x_nullish = x.is_none() || x.is_undefined();
            let y_nullish = y.is_none() || y.is_undefined();
            (x_nullish || y_nullish)
                .then(|| Value::from_bool((x_nullish && y_nullish) == (op == JS_OP_AEQ)))
        }
        _ => None,
    }
}

/// [`fast_binop`] for the fast handler variants (D8): it also declines what needs a call
/// (a float remainder, a comparison of contents), so those handlers keep no frame for it
/// and the generic variant decides instead. It repeats the cases rather than sharing them:
/// native callback loops inline [`fast_binop`], and their inlining is sensitive to its size.
#[inline(always)]
fn leaf_binop(op: u32, x: Value, y: Value) -> Option<Value> {
    if x.is_int() && y.is_int() {
        return int_binop(op, x, y);
    }
    if let (Some(a), Some(b)) = (number(x), number(y)) {
        return float_binop_no_rem(op, a, b);
    }
    match op {
        JS_OP_SEQ | JS_OP_SNE => {
            leaf_strict_eq(x, y).map(|equal| Value::from_bool(equal == (op == JS_OP_SEQ)))
        }
        JS_OP_AEQ | JS_OP_ANE => {
            let x_nullish = x.is_none() || x.is_undefined();
            let y_nullish = y.is_none() || y.is_undefined();
            (x_nullish || y_nullish)
                .then(|| Value::from_bool((x_nullish && y_nullish) == (op == JS_OP_AEQ)))
        }
        _ => None,
    }
}

/// [`leaf_binop`] in a fast handler variant, [`fast_binop`] in a generic one.
#[inline(always)]
fn handler_binop(o: impl Operands, op: u32, x: Value, y: Value) -> Option<Value> {
    if o.fast() { leaf_binop(op, x, y) } else { fast_binop(op, x, y) }
}

/// `op` on an int, float, bool, `null` or `undefined`, without running anything;
/// `None` for the sub-ops and values left to the slow path.
#[inline(always)]
pub fn fast_unary(op: u32, value: Value) -> Option<Value> {
    match op {
        JS_UNARY_NOT => return Some(Value::from_bool(!js_runtime::js_truthy(value))),
        JS_UNARY_BOOL => return Some(Value::from_bool(js_runtime::js_truthy(value))),
        // `ToString` of a string is the string itself (a template's string field).
        JS_UNARY_TOSTRING if value.is_str() => return Some(value),
        _ => {}
    }
    if value.is_int() {
        let a = value.as_int();
        return match op {
            JS_UNARY_POS | JS_UNARY_TONUMERIC => Some(value),
            JS_UNARY_INC => Some(int_or_float(a + 1)),
            JS_UNARY_DEC => Some(int_or_float(a - 1)),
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
        JS_UNARY_TONUMERIC | JS_UNARY_INC | JS_UNARY_DEC => {
            let step = match op {
                JS_UNARY_INC => 1,
                JS_UNARY_DEC => -1,
                _ => 0,
            };
            Some(if value.is_float() {
                if step == 0 { value } else { Value::from_f64(number + f64::from(step)) }
            } else if value.is_undefined() {
                Value::from_f64(f64::NAN)
            } else {
                int_or_float(number as i64 + i64::from(step))
            })
        }
        JS_UNARY_NEG => Some(Value::from_f64(-number)),
        JS_UNARY_BITNOT => Some(int32(i64::from(!js_runtime::js_to_int32_f64(number)))),
        _ => None,
    }
}

/// Resolves an exact string dictionary key without coercion or arbitrary key equality.
#[inline(always)]
fn fast_own(rt: &Rt, object: Value, key: Value, leaf: bool) -> Option<Option<Value>> {
    Gc::<Str>::exact(key)?;
    // Python dict subtypes and JS accessors must use their full property protocol.
    let dict = js_runtime::exact_js_dict(rt, object)?;
    if !crate::js_runtime::raw_readable(rt, dict) {
        return None;
    }
    if leaf { dict::probe_first_str(rt, dict, key) } else { dict::lookup_fast(rt, dict, key) }
}

#[inline(always)]
fn fast_dict_get(rt: &Rt, object: Value, key: Value, leaf: bool) -> Option<Value> {
    // A missing key on Object.create(null) has no inherited fallback.
    fast_own(rt, object, key, leaf)?.or_else(|| {
        (!object.is_dict() && js_runtime::proto_dict_proto(rt, object).is_none()).then_some(Value::UNDEFINED)
    })
}

/// The inexpensive canonical GET_PROP cases while a site is cold or quickening is off.
#[inline(always)]
fn fast_get_prop(rt: &Rt, object: Value, name: Value, leaf: bool) -> Option<Value> {
    if Gc::<Dict>::downcast(object).is_some() {
        return fast_dict_get(rt, object, name, leaf);
    }
    let name = Gc::<Str>::exact(name)?;
    if string::narrow_units(&name) != Some(b"length") {
        return None;
    }
    if let Some(items) = Gc::<List>::exact(object) {
        Value::int(list::len(items) as i64)
    } else {
        Value::int(string::utf16_len(Gc::<Str>::exact(object)?) as i64)
    }
}

/// The inexpensive canonical GET_ELEM cases; out-of-bounds goes through the runtime.
#[inline(always)]
fn fast_get_elem(rt: &Rt, object: Value, key: Value, leaf: bool) -> Option<Value> {
    if let Some(items) = Gc::<List>::exact(object) {
        if !key.is_int() {
            return None;
        }
        let index = usize::try_from(key.as_int()).ok()?;
        return js_cache::array_load(items, index);
    }
    if object.is_obj() && let Some(value) = js_runtime::typed_array::indexed_get(&object, key) {
        return Some(value);
    }
    fast_dict_get(rt, object, key, leaf)
}

// ── slow paths ──────────────────────────────────────────────────────────────────────

/// Slow path of `JS_BINOP`/`JS_BINOP_K` (and of `JS_BR_CMP` with the matching sub-op).
///
/// # Safety
/// `th` is the running thread with `pc` and `base` published (`slow!`).
#[cold]
#[inline(never)]
unsafe extern "C" fn binop_slow(th: *mut Thread, op: u32, x: Value, y: Value) -> u64 {
    if js_runtime::js_heap_integers(x, y) {
        // SAFETY: caller contract.
        return unsafe { bigint_binop_slow(th, op, x, y) };
    }
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    to_abi(js_runtime::js_binop_slow(vm, op, x, y))
}

/// Slow path of `+` with a string operand: a string or primitive joined in one allocation
/// ([`js_runtime::js_concat_primitive`]) without the general operator's dispatch, else
/// [`binop_slow`]'s conversions.
///
/// # Safety
/// As [`binop_slow`].
#[cold]
#[inline(never)]
unsafe extern "C" fn concat_slow(th: *mut Thread, x: Value, y: Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    match js_runtime::js_concat_primitive(&mut vm.rt, x, y) {
        Some(joined) => to_abi(joined),
        None => to_abi(js_runtime::js_binop_slow(vm, JS_OP_ADD, x, y)),
    }
}

/// [`binop_slow`] of two heap integers: two `BigInt`s skip the Python-operand tests of the
/// general slow path, which takes any other pair.
///
/// # Safety
/// As [`binop_slow`].
#[cold]
#[inline(never)]
unsafe extern "C" fn bigint_binop_slow(th: *mut Thread, op: u32, x: Value, y: Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    let result = match js_runtime::js_bigint_operator(&mut vm.rt, op, x, y) {
        Some(result) => result,
        None => js_runtime::js_binop_slow(vm, op, x, y),
    };
    to_abi(result)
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

/// `ToString` of an int (`JS_UNARY` with `TOSTRING`): its digits written straight into a new
/// string, without the generic conversion's dispatch.
///
/// # Safety
/// As [`binop_slow`].
#[inline(never)]
unsafe extern "C" fn int_to_string(th: *mut Thread, value: i64) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(string::from_i64(rt, value))
}

/// A narrow argument instruction that cannot raise, allocate, poll or invoke user code.
#[cfg(not(target_family = "wasm"))]
pub(crate) enum MethodArg {
    Slot(usize),
    Constant(usize),
    Immediate(Value),
}

#[cfg(not(target_family = "wasm"))]
impl MethodArg {
    #[inline(always)]
    pub(crate) fn decode(ins: Ins) -> Option<Self> {
        Some(match ins.op_byte() {
            b if b == Op::MOVE as u8 => Self::Slot(ins.d()),
            b if b == Op::LOAD_CONST as u8 => Self::Constant(ins.d()),
            b if b == Op::LOAD_SMALLINT as u8 => {
                Self::Immediate(Value::int(ins.sd() as i64).expect("narrow signed immediate fits"))
            }
            b if b == Op::LOAD_BOOL as u8 => Self::Immediate(Value::from_bool(ins.d() != 0)),
            b if b == Op::LOAD_NONE as u8 => Self::Immediate(Value::NONE),
            _ => return None,
        })
    }

    /// # Safety
    /// Decoded from the verified instruction whose destination is `dst` in the live frame.
    #[inline(always)]
    pub(crate) unsafe fn stage(self, st: &mut St, dst: usize) {
        // SAFETY: register and constant indices belong to this instruction.
        unsafe {
            let value = match self {
                Self::Slot(src) => st.r(src),
                Self::Constant(index) => st.k(index),
                Self::Immediate(value) => value,
            };
            st.w(dst, value);
        }
    }
}

/// The site's unique canonical tail: zero or more narrow loads directly into successive
/// argument slots, then a narrow call of exactly that method window. At run time the
/// execution copy and dispatch table still decide whether each word can run inline.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn method_call_span(words: &[Ins]) -> u8 {
    let Some((&load, tail)) = words.split_first() else { return 0 };
    if load.op_byte() != Op::JS_LOAD_METHOD as u8 {
        return 0; // WIDE
    }
    let receiver = load.a() + 2;
    for (index, &ins) in tail.iter().take(usize::from(u8::MAX)).enumerate() {
        if ins.op_byte() == Op::CALL_METHOD as u8 && ins.b() == receiver && ins.c() == index {
            return (index + 1) as u8;
        }
        if ins.a() != receiver + 1 + index || MethodArg::decode(ins).is_none() {
            break;
        }
    }
    0
}

/// Trains an attribute site before generic semantics run. Inspection cannot re-enter JS
/// (nor does it depend on an operand remaining in its slot after arbitrary JS has run).
///
/// # Safety
/// The published frame roots operands and `owner`; `site` is the verified member record.
unsafe fn train_attr(
    vm: &mut VmThread,
    owner: Gc<Code>,
    form: Op,
    site: *mut AttrCache,
    object: Value,
) {
    // SAFETY: caller contract; a raw address is not borrowed across the probe.
    let (state, storage, name) = unsafe {
        (&raw mut (*site).state, &raw mut (*site).js, (*site).name)
    };
    // SAFETY: this instruction is in its generic body with a live record.
    if unsafe { quicken::due(state) } {
        let plan = js_cache::probe_attr(&mut vm.rt, form.canonical(), object, name);
        if plan.is_none() {
            vm.rt.clear_exception();
        }
        // SAFETY: the published frame roots the code and operands.
        unsafe { js_cache::install(&mut vm.rt, owner, form, state, storage, plan) };
        // SAFETY: the live site; a failed or poisoned attempt clears its mirror.
        unsafe { js_cache::mirror_first_way(&mut *site, form, object) };
        #[cfg(not(target_family = "wasm"))]
        if form == Op::JS_LOAD_METHOD_CACHED {
            // SAFETY: slow! published this load's first word in the owner's execution copy.
            unsafe {
                let pc = owner.pc_of(vm.rt.th.pc) as usize;
                (*site).method_call_span = method_call_span(&owner.canon()[pc..]);
            }
        }
    }
}

/// Slow property load, also used to train a cold site.
///
/// # Safety
/// The published frame roots the operands and the live site belonging to `owner`.
#[cold]
#[inline(never)]
unsafe extern "C" fn get_prop_slow(
    th: *mut Thread,
    owner: Gc<Code>,
    site: *mut AttrCache,
    object: Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    // SAFETY: the slow path's contract applies to the probe.
    unsafe { train_attr(vm, owner, Op::JS_GET_PROP_CACHED, site, object) };
    to_abi(js_runtime::js_get_prop_slow(vm, object, unsafe { (*site).name }))
}

/// Trains a cold read site whose own JS getter the handler runs as a frame above: the read
/// itself happens there.
///
/// # Safety
/// As [`get_prop_slow`].
#[cold]
#[inline(never)]
unsafe extern "C" fn train_get_prop(
    th: *mut Thread,
    owner: Gc<Code>,
    site: *mut AttrCache,
    object: Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    // SAFETY: the slow path's contract applies to the probe.
    unsafe { train_attr(vm, owner, Op::JS_GET_PROP_CACHED, site, object) };
    Value::NONE.to_bits()
}

/// An interpreter cache hit on a constructor's own accessor: its getter runs with the
/// constructor as `this`; no getter reads `undefined`.
#[cold]
#[inline(never)]
unsafe extern "C" fn class_getter_load(th: *mut Thread, getter: Value, object: Value) -> u64 {
    if getter.is_undefined() {
        return Value::UNDEFINED.to_bits();
    }
    // SAFETY: slow! published the frame and its receiver.
    let rt = unsafe { Rt::from_thread(th) };
    // The getter can delete its own descriptor, the only other reference to it.
    to_abi(abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, getter);
        js_runtime::call_this(rt, getter, object, &[])
    }))
}

/// An interpreter cache hit whose getter can allocate, re-enter, or raise.
#[cold]
#[inline(never)]
unsafe extern "C" fn native_getter_load(th: *mut Thread, descriptor: Value, object: Value) -> u64 {
    // SAFETY: slow! published the frame and its receiver; the receiver's type keeps
    // the version-matched descriptor live.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(objects::descr::getset_get(rt, descriptor, object))
}

/// Slow property store, also used to train a cold site.
///
/// # Safety
/// As [`get_prop_slow`].
#[cold]
#[inline(never)]
unsafe extern "C" fn set_prop_slow(
    th: *mut Thread,
    owner: Gc<Code>,
    site: *mut AttrCache,
    object: Value,
    value: Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    // SAFETY: the slow path's contract applies to the probe. Its plans store only where no
    // class member intercepts, which a field definition does the same way.
    unsafe { train_attr(vm, owner, Op::JS_SET_PROP_CACHED, site, object) };
    // SAFETY: the live site is an element of `owner`'s attribute site array.
    let (name, index) = unsafe { ((*site).name, site.cast_const().offset_from_unsigned(owner.attr_sites().as_ptr())) };
    unit_to_abi(if owner.is_field_site(index) {
        js_runtime::js_define_field_slow(vm, object, name, value)
    } else {
        js_runtime::js_set_prop_slow(vm, object, name, value)
    })
}

/// Slow method lookup; the receiver output is untouched on failure.
///
/// # Safety
/// As [`get_prop_slow`]; `receiver` is the verified output register.
#[cold]
#[inline(never)]
unsafe extern "C" fn load_method_slow(
    th: *mut Thread,
    owner: Gc<Code>,
    site: *mut AttrCache,
    object: Value,
    receiver: *mut Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    // SAFETY: the slow path's contract applies to the probe.
    unsafe { train_attr(vm, owner, Op::JS_LOAD_METHOD_CACHED, site, object) };
    to_abi(js_runtime::js_load_method_slow(vm, object, unsafe { (*site).name }).map(
        |(callable, self_value)| {
            // SAFETY: verified output slot, written only on success.
            unsafe { receiver.write(self_value) };
            callable
        },
    ))
}

/// Trains a computed-key site before canonical lookup/store.
///
/// # Safety
/// The published frame roots the operands and the live site belonging to `owner`.
unsafe fn train_elem(
    vm: &mut VmThread,
    owner: Gc<Code>,
    form: Op,
    site: *mut ItemCache,
    object: Value,
    key: Value,
) {
    // SAFETY: caller contract; raw addresses are not borrowed across the probe.
    let (state, storage) = unsafe { (&raw mut (*site).state, &raw mut (*site).js) };
    // SAFETY: the site is live.
    if unsafe { quicken::due(state) } {
        let plan = js_cache::probe_elem(&mut vm.rt, object, key, form.canonical() == Op::JS_GET_ELEM);
        // SAFETY: the published frame roots the code and operands.
        unsafe { js_cache::install(&mut vm.rt, owner, form, state, storage, plan) };
        if matches!(form, Op::JS_GET_ELEM_CACHED | Op::JS_SET_ELEM_CACHED) {
            unsafe { js_cache::set_element_shortcut(&mut *site) };
        }
    }
}

/// # Safety
/// As [`train_elem`].
#[cold]
#[inline(never)]
unsafe extern "C" fn get_elem_slow(
    th: *mut Thread,
    owner: Gc<Code>,
    site: *mut ItemCache,
    object: Value,
    key: Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    // SAFETY: the slow path's contract applies to the probe.
    unsafe { train_elem(vm, owner, Op::JS_GET_ELEM_CACHED, site, object, key) };
    to_abi(js_runtime::js_get_elem_slow(vm, object, key))
}

/// # Safety
/// As [`train_elem`].
#[cold]
#[inline(never)]
unsafe extern "C" fn set_elem_slow(
    th: *mut Thread,
    owner: Gc<Code>,
    site: *mut ItemCache,
    object: Value,
    key: Value,
    value: Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    // SAFETY: the slow path's contract applies to the probe.
    unsafe { train_elem(vm, owner, Op::JS_SET_ELEM_CACHED, site, object, key) };
    unit_to_abi(js_runtime::js_set_elem_slow(vm, object, key, value))
}

// ── bodies ──────────────────────────────────────────────────────────────────────────

/// `R[A] = binop(x, y, op)`: the fast path, else [`binop_slow`].
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
unsafe fn binop_into(st: &mut St, o: impl Operands, op: u32, x: Value, y: Value) -> Ctl {
    // `+` with a string never takes a numeric path: the generic variant (where a fast one
    // that declined continues) tests for it first.
    let value = if !o.fast() && op == JS_OP_ADD && (x.is_str() || y.is_str()) {
        slow!(st, o, concat_slow(st.th, x, y))
    } else if let Some(value) = handler_binop(o, op, x, y) {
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
    if op == JS_OP_PREPARE_KEY {
        if js_runtime::is_primitive(y) {
            // SAFETY: A is a verified destination.
            unsafe { st.w(o.a(), y) };
            return Ctl::Next;
        }
        // SAFETY: handler-body contract. Key preparation has no numeric cache action.
        return unsafe { binop_into(st, o, op, x, y) };
    }
    // `key in object` on a plain object: the fast variant finds an own interned key, the
    // generic one also looks it up there and in `Object.prototype` before the general walk.
    if op == JS_OP_IN
        // SAFETY: the running runtime, read only.
        && let Some(found) = js_cache::has_property(unsafe { Rt::from_thread_ref(st.th) }, x, y, o.fast())
    {
        // SAFETY: A is a verified destination.
        unsafe { st.w(o.a(), Value::from_bool(found)) };
        return Ctl::Next;
    }
    if compiler::opflags::js_numeric_operator(op) {
        // SAFETY: verified numeric selector with a binary site from the loader.
        let site = unsafe { js_bin_site(st.kbase, o.start()) };
        // SAFETY: the binary site is live. Stress can force this canonical form while
        // the counter is SPECIALISED; that execution neither trains nor uses the action.
        if unsafe { (*site).state.counter } < SPECIALISED {
            generic!(st, o);
            // SAFETY: this is the generic handler with an instruction start and live site.
            unsafe { train_binary(st.th, o.start(), site, op, x, y) };
        }
    }
    // SAFETY: handler-body contract.
    unsafe { binop_into(st, o, op, x, y) }
}

/// Guarded immediate arithmetic. The opcode fixes the operation; the hit path does not
/// load the operator extension or the independently allocated site record.
#[inline(always)]
unsafe fn int_arithmetic<const ADD: bool>(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: canonical JS_BINOP layout verified the inputs and extension.
    let (x, y) = unsafe { (st.r(o.b()), st.r(o.c())) };
    if x.is_int() && y.is_int() {
        let result = if ADD { x.int_add(y) } else { x.int_sub(y) }.unwrap_or_else(|| {
            let (a, b) = (x.as_int() as f64, y.as_int() as f64);
            Value::from_f64(if ADD { a + b } else { a - b })
        });
        unsafe {
            st.pc = st.pc.add(1);
            st.w(o.a(), result);
        }
        return Ctl::Next;
    }
    generic!(st, o);
    // SAFETY: guard failure left all operands intact, PC still points at the extension.
    unsafe {
        let site = js_bin_site(st.kbase, o.start());
        quicken::miss(st.th, o.start(), &raw mut (*site).state);
        JS_BINOP(st, o)
    }
}

/// # Safety
/// Handler-body contract for the quickened add opcode.
#[inline(always)]
pub unsafe fn JS_BINOP_INT_ADD(st: &mut St, o: impl Operands) -> Ctl {
    unsafe { int_arithmetic::<true>(st, o) }
}

/// # Safety
/// Handler-body contract for the quickened subtract opcode.
#[inline(always)]
pub unsafe fn JS_BINOP_INT_SUB(st: &mut St, o: impl Operands) -> Ctl {
    unsafe { int_arithmetic::<false>(st, o) }
}

/// The numeric quickened form. A guard miss runs the canonical operation once.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_BINOP_NUMERIC(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified inputs and binary record. Leave PC at X on a miss.
    let (x, y, site) = unsafe { (st.r(o.b()), st.r(o.c()), js_bin_site(st.kbase, o.start())) };
    // SAFETY: site was allocated for this instruction; X is the immutable operator word.
    let result = match unsafe { (*site).action } {
        BinaryAction::IntMul if x.is_int() && y.is_int() => int_binop(JS_OP_MUL, x, y),
        BinaryAction::Int if x.is_int() && y.is_int() => int_binop(unsafe { (*st.pc).bits() }, x, y),
        BinaryAction::Float if x.is_float() && y.is_float() => {
            float_binop(unsafe { (*st.pc).bits() }, x.as_f64(), y.as_f64())
        }
        BinaryAction::Number => fast_numbers(unsafe { (*st.pc).bits() }, x, y),
        _ => None,
    };
    if let Some(value) = result {
        // SAFETY: consume the X word and write the verified output.
        unsafe {
            let _ = st.fetch();
            st.w(o.a(), value);
        }
        return Ctl::Next;
    }
    generic!(st, o);
    // SAFETY: the miss leaves all operands untouched for the canonical body.
    unsafe {
        quicken::miss(st.th, o.start(), &raw mut (*site).state);
        JS_BINOP(st, o)
    }
}

/// # Safety
/// The running thread owns `site`, the state of the numeric binary instruction at `pc`.
#[cold]
#[inline(never)]
unsafe fn train_binary(
    th: *mut Thread,
    pc: *const abi::Ins,
    site: *mut JsBinSite,
    op: u32,
    x: Value,
    y: Value,
) {
    // SAFETY: caller contract.
    let state = unsafe { &raw mut (*site).state };
    if !unsafe { quicken::due(state) } {
        return;
    }
    let old = unsafe { (*site).action };
    let action = if x.is_int()
        && y.is_int()
        && !matches!(old, BinaryAction::Float | BinaryAction::Number)
    {
        match op {
            JS_OP_ADD => BinaryAction::IntAdd,
            JS_OP_SUB => BinaryAction::IntSub,
            JS_OP_MUL => BinaryAction::IntMul,
            _ => BinaryAction::Int,
        }
    } else if x.is_float()
        && y.is_float()
        && matches!(old, BinaryAction::None | BinaryAction::Float)
    {
        BinaryAction::Float
    } else if number(x).is_some() && number(y).is_some() {
        BinaryAction::Number
    } else {
        BinaryAction::None
    };
    // SAFETY: the driver owns this thread, current instruction and live site.
    unsafe {
        if action == BinaryAction::None {
            quicken::failed(th, state, Op::JS_BINOP);
        } else {
            (*site).action = if quicken::poisoned(th) { BinaryAction::None } else { action };
            let opcode = match (*site).action {
                BinaryAction::IntAdd => Op::JS_BINOP_INT_ADD,
                BinaryAction::IntSub => Op::JS_BINOP_INT_SUB,
                _ => Op::JS_BINOP_NUMERIC,
            };
            quicken::install(th, pc, opcode, state);
        }
    }
}

/// `JS_BINOP_K A, B, C + X:FLG`: operator X on `R[B]` and `K[C]`.
/// `JS_BINOP_K_LEFT` makes the constant the left operand.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_BINOP_K(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands; the X word exists.
    let (value, constant, flags) = unsafe { (st.r(o.b()), st.k(o.c()), st.fetch().bits()) };
    // `x + k`, `k + x` and `x - k` on immediate ints skip the operand order and the operator
    // switch. A result outside the immediate range is a float, made by the general path.
    if value.is_int() && constant.is_int() {
        let result = if flags & !JS_BINOP_K_LEFT == JS_OP_ADD {
            value.int_add(constant)
        } else if flags == JS_OP_SUB {
            value.int_sub(constant)
        } else {
            None
        };
        if let Some(result) = result {
            // SAFETY: A is a verified register.
            unsafe { st.w(o.a(), result) };
            return Ctl::Next;
        }
    }
    let (x, y) = if flags & JS_BINOP_K_LEFT != 0 {
        (constant, value)
    } else {
        (value, constant)
    };
    // SAFETY: handler-body contract.
    unsafe { binop_into(st, o, flags & !JS_BINOP_K_LEFT, x, y) }
}

/// Proves an already-bound object without consulting the runtime. Only generic heap
/// values with integer or native storage can hide a JS BigInt or Symbol.
#[inline(always)]
pub fn keep_sloppy_this(value: Value) -> bool {
    const LIST_MIN: u64 = Value::NAN_BASE | ((abi::Kind::List as u64) << 47);
    // Exact lists and dicts share the same high halfword.
    if value.to_bits() >> 48 == LIST_MIN >> 48 {
        return true;
    }
    if value.to_bits() >= LIST_MIN {
        return !value.is_bigint();
    }
    if value.is_obj() {
        // SAFETY: the OBJ tag represents a live heap object with a GC header.
        let kind = unsafe { (*value.as_ptr::<abi::GcHeader>()).kind() };
        return !matches!(kind, abi::ObjKind::BigInt | abi::ObjKind::Native);
    }
    false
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
    // `++`/`--` on a number: one range test of the operator, then the operand's tag, ahead of
    // `fast_unary`'s switch.
    if op.wrapping_sub(JS_UNARY_INC) <= JS_UNARY_DEC - JS_UNARY_INC {
        let up = op == JS_UNARY_INC;
        if value.is_int() {
            const UP: Value = Value::int(1).unwrap();
            const DOWN: Value = Value::int(-1).unwrap();
            if let Some(result) = value.int_add(if up { UP } else { DOWN }) {
                // SAFETY: verified destination register.
                unsafe { st.w(o.a(), result) };
                return Ctl::Next;
            }
            // Leaving the immediate range is a branch to the generic variant, never a
            // select: a conversion on the hit path would sit on the loop counter's
            // dependency chain.
            generic!(st, o);
        } else if value.is_float() {
            let result = Value::from_f64(value.as_f64() + if up { 1.0 } else { -1.0 });
            // SAFETY: verified destination register.
            unsafe { st.w(o.a(), result) };
            return Ctl::Next;
        }
    }
    if op == JS_UNARY_SLOPPY_THIS && keep_sloppy_this(value) {
        return Ctl::Next;
    }
    let result = if let Some(result) = fast_unary(op, value) {
        result
    } else if op == JS_UNARY_TOSTRING && value.is_int() {
        slow!(st, o, int_to_string(st.th, value.as_int()))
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

/// `JS_BR_CMP` on two immediate ints, as one bit test instead of a switch on the
/// comparison: bit `selector * 3 + ordering` is set when the branch is taken, where
/// `selector = C & JS_BR_CMP_MAX` (the comparison id and the sense) and `ordering` is 0, 1
/// or 2 for a left operand less than, equal to or greater than the right one.
const INT_BRANCHES: u64 = {
    let mut table = 0;
    let mut selector = 0;
    while selector <= JS_BR_CMP_MAX {
        let mut ordering = 0;
        while ordering < 3 {
            let truth = match JS_OP_SEQ + (selector >> 1) {
                JS_OP_SEQ | JS_OP_AEQ => ordering == 1,
                JS_OP_SNE | JS_OP_ANE => ordering != 1,
                JS_OP_LT => ordering == 0,
                JS_OP_LE => ordering != 2,
                JS_OP_GT => ordering == 2,
                _ => ordering != 0,
            };
            if truth == (selector & JS_BR_CMP_SENSE_BIT != 0) {
                table |= 1 << (selector * 3 + ordering);
            }
            ordering += 1;
        }
        selector += 1;
    }
    table
};

/// `JS_BR_CMP A, B, C + X:J`: jump by X when `R[A] <cmp> R[B]` equals the sense, with
/// `C = (cmp << 1) | sense`. `JS_BR_CMP_CONST` selects `K[B]`; `JS_BR_CMP_CONST_LEFT`
/// puts it first. Comparison ids are the `JS_BINOP` sub-ops `JS_OP_SEQ..=JS_OP_GE`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_BR_CMP(st: &mut St, o: impl Operands) -> Ctl {
    let flags = o.c() as u32;
    // SAFETY: verified input and X word.
    let (value, jump) = unsafe { (st.r(o.a()), st.fetch().x_displacement()) };
    // SAFETY: verification checked B according to the constant flag.
    let other = unsafe {
        if flags & JS_BR_CMP_CONST != 0 {
            st.k(o.b())
        } else {
            st.r(o.b())
        }
    };
    let (x, y) = if flags & JS_BR_CMP_CONST_LEFT != 0 {
        (other, value)
    } else {
        (value, other)
    };
    if x.is_int() && y.is_int() {
        // The payloads moved to the top of the word order as the ints do: no sign extension.
        let (a, b) = ((x.to_bits() << 17) as i64, (y.to_bits() << 17) as i64);
        let ordering = u32::from(a >= b) + u32::from(a > b);
        if INT_BRANCHES >> ((flags & JS_BR_CMP_MAX) * 3 + ordering) & 1 != 0 {
            branch!(st, o, jump);
        }
        return Ctl::Next;
    }
    let op = JS_OP_SEQ + ((flags & JS_BR_CMP_MAX) >> 1);
    let truth = if matches!(op, JS_OP_SEQ | JS_OP_SNE) && (x.is_undefined() || y.is_undefined()) {
        (x == y) == (op == JS_OP_SEQ)
    } else if let Some(result) = handler_binop(o, op, x, y) {
        js_runtime::js_truthy(result)
    } else {
        js_runtime::js_truthy(slow!(st, o, binop_slow(st.th, op, x, y)))
    };
    if truth == (flags & JS_BR_CMP_SENSE_BIT != 0) {
        branch!(st, o, jump);
    }
    Ctl::Next
}

// ── hot bodies ──────────────────────────────────────────────────────────────────────

/// The threaded driver's fast handlers of `JS_UNARY`, `JS_BINOP_K`, `JS_BR_CMP` and
/// `JS_BINOP_NUMERIC` run these bodies: numbers only, no call and no other path, so the
/// handler keeps no stack frame and no spill. Every other operand returns `BAIL` before any
/// effect, and the handler passes the instruction to its warm handler, the full fast body
/// (`crate::dispatch`).
#[cfg(not(target_family = "wasm"))]
#[expect(non_snake_case, reason = "hot bodies are named after their opcodes")]
#[expect(
    clippy::comparison_chain,
    reason = "a `match` on `Ordering` compiles to more instructions on these hit paths"
)]
pub mod hot {
    use super::*;


    /// The bits of `JS_BR_CMP`'s C that select the outcome for a known relation of its two
    /// operands: the comparison id, the sense and `JS_BR_CMP_CONST_LEFT`.
    const HOT_SELECTOR: u32 = JS_BR_CMP_MAX | JS_BR_CMP_CONST_LEFT;

    /// Bit `C & HOT_SELECTOR` of `relation_mask(r)` is set when `JS_BR_CMP` jumps with `R[A]`
    /// and its other operand in relation `r` (0 less, 1 equal, 2 greater, 3 unordered).
    /// `JS_BR_CMP_CONST_LEFT` compares the constant first, so its bits use the mirrored relation.
    const fn relation_mask(relation: u32) -> u64 {
        let mut mask = 0;
        let mut selector = 0;
        while selector <= HOT_SELECTOR {
            if selector & !HOT_SELECTOR == 0 {
                let relation = if selector & JS_BR_CMP_CONST_LEFT != 0 && relation != 1 && relation != 3 {
                    2 - relation
                } else {
                    relation
                };
                let truth = match JS_OP_SEQ + ((selector & JS_BR_CMP_MAX) >> 1) {
                    JS_OP_SEQ | JS_OP_AEQ => relation == 1,
                    JS_OP_SNE | JS_OP_ANE => relation != 1,
                    JS_OP_LT => relation == 0,
                    JS_OP_LE => relation <= 1,
                    JS_OP_GT => relation == 2,
                    _ => relation == 1 || relation == 2,
                };
                if truth == (selector & JS_BR_CMP_SENSE_BIT != 0) {
                    mask |= 1 << selector;
                }
            }
            selector += 1;
        }
        mask
    }

    /// Whether `x` and `y` are equal under `JS_BR_CMP` flags `flags` when that comparison is an
    /// equality and one operand is `undefined` or `null`: identity for `===`/`!==`, both
    /// nullish for `==`/`!=` (no other value is loosely equal to either). `None` otherwise.
    #[inline(always)]
    fn nullish_equality(flags: u32, x: Value, y: Value) -> Option<bool> {
        let nullish = |v: Value| v.is_none() || v.is_undefined();
        if !nullish(x) && !nullish(y) {
            return None;
        }
        match JS_OP_SEQ + ((flags & JS_BR_CMP_MAX) >> 1) {
            JS_OP_SEQ | JS_OP_SNE => Some(x == y),
            JS_OP_AEQ | JS_OP_ANE => Some(nullish(x) && nullish(y)),
            _ => None,
        }
    }

    /// [`relation_mask`] of each relation.
    const BR_LESS: u64 = relation_mask(0);
    /// See [`BR_LESS`].
    const BR_EQUAL: u64 = relation_mask(1);
    /// See [`BR_LESS`].
    const BR_GREATER: u64 = relation_mask(2);
    /// See [`BR_LESS`].
    const BR_UNORDERED: u64 = relation_mask(3);

    /// `JS_UNARY`'s hot body: `++`/`--` on an immediate int that stays in range, or on a float;
    /// `ToString` of a string (a template's string part), which is the string.
    ///
    /// # Safety
    /// Handler-body contract, fast variant only.
    #[inline(always)]
    pub unsafe fn JS_UNARY(st: &mut St, o: impl Operands) -> Ctl {
        // SAFETY: verified input register.
        let value = unsafe { st.r(o.b()) };
        let op = o.c() as u32;
        // A copy per direction, each adding a constant.
        let result = if op == JS_UNARY_INC {
            step(value, Value::int(1).unwrap(), 1.0)
        } else if op == JS_UNARY_DEC {
            step(value, Value::int(-1).unwrap(), -1.0)
        } else if op == JS_UNARY_TOSTRING && value.is_str() {
            Some(value)
        } else if op == JS_UNARY_SLOPPY_THIS && super::keep_sloppy_this(value) {
            return Ctl::Next;
        } else {
            None
        };
        if let Some(result) = result {
            // SAFETY: verified destination register.
            unsafe { st.w(o.a(), result) };
            return Ctl::Next;
        }
        Ctl::Exit(crate::slow::BAIL)
    }

    /// `value + delta` for `++`/`--` on an int staying in the immediate range or on a float.
    #[inline(always)]
    fn step(value: Value, delta: Value, float_delta: f64) -> Option<Value> {
        if value.is_int() {
            value.int_add(delta)
        } else if value.is_float() {
            Some(Value::from_f64(value.as_f64() + float_delta))
        } else {
            None
        }
    }

    /// `JS_BINOP_K`'s hot body: an operator on two numbers decided without a call (not a float
    /// remainder, not an int sum leaving the immediate range).
    ///
    /// # Safety
    /// Handler-body contract, fast variant only.
    #[inline(always)]
    pub unsafe fn JS_BINOP_K(st: &mut St, o: impl Operands) -> Ctl {
        // SAFETY: verified operands; the X word exists. It is read, not consumed, so a miss
        // leaves `st` as the handler received it.
        let (value, constant, flags) = unsafe { (st.r(o.b()), st.k(o.c()), (*st.pc).bits()) };
        let op = flags & !JS_BINOP_K_LEFT;
        // A copy per operand order, so neither selects its operands at run time.
        let result = if flags & JS_BINOP_K_LEFT == 0 {
            hot_numbers(op, value, constant)
        } else {
            hot_numbers(op, constant, value)
        }
        .or_else(|| hot_strict_eq(op, value, constant));
        if let Some(result) = result {
            // SAFETY: consume the X word; A is a verified register.
            unsafe {
                st.pc = st.pc.add(1);
                st.w(o.a(), result);
            }
            return Ctl::Next;
        }
        Ctl::Exit(crate::slow::BAIL)
    }

    /// `===`/`!==` of two values that are not both numbers, decided without a call: the same
    /// value, two strings [`leaf_str_eq`] decides, or `undefined`/`null` against another;
    /// `None` for any other operator or pair.
    #[inline(always)]
    fn hot_strict_eq(op: u32, x: Value, y: Value) -> Option<Value> {
        if op != JS_OP_SEQ && op != JS_OP_SNE {
            return None;
        }
        let nullish = |v: Value| v.is_none() || v.is_undefined();
        // Strings before the nullish tests: the common unequal pair needs no other test.
        let equal = if x == y && !x.is_float() {
            true
        } else if let (Some(a), Some(b)) = (Gc::<Str>::exact(x), Gc::<Str>::exact(y)) {
            leaf_str_eq(a, b)?
        } else if nullish(x) || nullish(y) {
            false
        } else {
            return None;
        };
        Some(Value::from_bool(equal == (op == JS_OP_SEQ)))
    }

    /// `op` on two numbers without a call: [`int_binop`] on two ints (an int sum checked first),
    /// else [`float_binop_no_rem`]; `None` for anything else and for an int sum leaving the
    /// immediate range.
    #[inline(always)]
    fn hot_numbers(op: u32, x: Value, y: Value) -> Option<Value> {
        // One shift per operand gives both tests: ints carry exactly `INT_TAG` above the 47
        // payload bits, and every float's top 17 bits are below it.
        const INT_TAG: u64 = Value::TAGGED_MIN >> 47;
        let (x_tag, y_tag) = (x.to_bits() >> 47, y.to_bits() >> 47);
        if x_tag == INT_TAG && y_tag == INT_TAG {
            return if op == JS_OP_ADD { x.int_add(y) } else { int_binop(op, x, y) };
        }
        let a = if x_tag < INT_TAG {
            x.as_f64()
        } else if x_tag == INT_TAG {
            x.as_int() as f64
        } else {
            return None;
        };
        let b = if y_tag < INT_TAG {
            y.as_f64()
        } else if y_tag == INT_TAG {
            y.as_int() as f64
        } else {
            return None;
        };
        float_binop_no_rem(op, a, b)
    }

    /// `JS_BINOP_NUMERIC`'s hot body: the site's action on operands that match it, without a
    /// call (no float remainder) and without leaving the immediate range on an int sum.
    ///
    /// # Safety
    /// Handler-body contract, fast variant only.
    #[inline(always)]
    pub unsafe fn JS_BINOP_NUMERIC(st: &mut St, o: impl Operands) -> Ctl {
        // SAFETY: verified inputs, binary record and X word, which is read, not consumed.
        let (x, y, site, op) =
            unsafe { (st.r(o.b()), st.r(o.c()), js_bin_site(st.kbase, o.start()), (*st.pc).bits()) };
        // The operands' types pick the operation and the action only admits it: a bit test
        // instead of a switch. An `IntMul` site's operator is `*`.
        const INTS: u32 = 1 << BinaryAction::IntMul as u32
            | 1 << BinaryAction::Int as u32
            | 1 << BinaryAction::Number as u32;
        const FLOATS: u32 = 1 << BinaryAction::Float as u32 | 1 << BinaryAction::Number as u32;
        // SAFETY: site was allocated for this instruction.
        let action = unsafe { (*site).action };
        let admits = |actions: u32| actions >> action as u32 & 1 != 0;
        let result = if x.is_int() && y.is_int() {
            if admits(INTS) { int_binop(op, x, y) } else { None }
        } else if x.is_float() && y.is_float() {
            if admits(FLOATS) { float_binop_no_rem(op, x.as_f64(), y.as_f64()) } else { None }
        } else if action == BinaryAction::Number {
            hot_numbers(op, x, y)
        } else {
            None
        };
        if let Some(result) = result {
            // SAFETY: consume the X word; A is a verified register.
            unsafe {
                st.pc = st.pc.add(1);
                st.w(o.a(), result);
            }
            return Ctl::Next;
        }
        Ctl::Exit(crate::slow::BAIL)
    }

    /// `JS_BR_CMP`'s hot body: two numbers, the outcome read from the relation masks.
    ///
    /// # Safety
    /// Handler-body contract, fast variant only.
    #[inline(always)]
    pub unsafe fn JS_BR_CMP(st: &mut St, o: impl Operands) -> Ctl {
        let flags = o.c() as u32;
        // SAFETY: verified inputs; verification checked B according to the constant flag.
        let (x, y) = unsafe {
            (st.r(o.a()), if flags & JS_BR_CMP_CONST != 0 { st.k(o.b()) } else { st.r(o.b()) })
        };
        let outcomes = if x.is_int() && y.is_int() {
            // The payloads moved to the top of the word order as the ints do.
            let (a, b) = ((x.to_bits() << 17) as i64, (y.to_bits() << 17) as i64);
            if a < b {
                BR_LESS
            } else if a > b {
                BR_GREATER
            } else {
                BR_EQUAL
            }
        } else if let (Some(a), Some(b)) = (number(x), number(y)) {
            if a < b {
                BR_LESS
            } else if a > b {
                BR_GREATER
            } else if a == b {
                BR_EQUAL
            } else {
                BR_UNORDERED
            }
        } else if let Some(equal) = nullish_equality(flags, x, y) {
            // Only the equality comparisons get here, whose masks read "unordered" as unequal.
            if equal { BR_EQUAL } else { BR_UNORDERED }
        } else {
            return Ctl::Exit(crate::slow::BAIL);
        };
        // SAFETY: the X word exists.
        let jump = unsafe { st.fetch().x_displacement() };
        if outcomes >> (flags & HOT_SELECTOR) & 1 != 0 {
            branch!(st, o, jump);
        }
        Ctl::Next
    }
}

/// `JS_GET_PROP A, B, C`: `R[A] = R[B].name` with `name = attr[C]`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_GET_PROP(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands, site and runtime.
    let (object, site, rt) = unsafe {
        (st.r(o.b()), attr_site(st, o.c()), Rt::from_thread_ref(st.th))
    };
    let state = unsafe { &raw mut (*site).state };
    let value = if unsafe { (*state).counter } != 0
        && let Some(value) = fast_get_prop(rt, object, unsafe { (*site).name }, o.fast())
    {
        // SAFETY: the live site counts down even when the canonical leaf succeeds.
        let _ = unsafe { quicken::due(state) };
        value
    } else if !o.fast() && unsafe { (*state).counter } == quicken::DISABLED
        // SAFETY: callback-free named reads only touch this runtime's caches.
        && let Some(value) = js_runtime::named_property(unsafe { Rt::from_thread(st.th) }, object, unsafe { (*site).name })
    {
        value
    } else if let Some(getter) = js_runtime::read_js_getter(rt, object, unsafe { (*site).name }) {
        // An own or inherited accessor's JS getter of at most `this` runs as a frame above, as a cached
        // getter does (`JS_GET_PROP_CACHED`), so a trace records its body inline.
        generic!(st, o);
        // SAFETY: the active frame roots the code and its site.
        let owner = unsafe { running_code(st) };
        let _ = slow!(st, o, train_get_prop(st.th, owner, site, object));
        // SAFETY: the getter takes the receiver alone. The instruction has no extension; its
        // return and exception continuations both point past the load.
        return unsafe { frame::enter_py_above(st, o, getter, js_runtime::getter_args(getter, &object), AfterCall::Write(o.a())) };
    } else {
        // SAFETY: the active frame roots the code and its site.
        let owner = unsafe { running_code(st) };
        slow!(st, o, get_prop_slow(st.th, owner, site, object))
    };
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// Guarded property load from the receiver's live storage, including polymorphic sites.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_GET_PROP_CACHED(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands, site and runtime.
    let (object, site, rt) = unsafe {
        (st.r(o.b()), attr_site(st, o.c()), Rt::from_thread_ref(st.th))
    };
    // SAFETY: the running frame roots the attribute site.
    let cache = unsafe { &*site };
    let hit = if o.fast() {
        js_cache::get_prop_leaf(rt, cache, object)
    } else if let Some(getter) = js_cache::dict_getter_hit(rt, cache, object) {
        // SAFETY: the receiver's proven accessor holds this getter of at most `this`. The
        // instruction has no extension; its return and exception continuations both point
        // past the load.
        return unsafe { frame::enter_py_above(st, o, getter, js_runtime::getter_args(getter, &object), AfterCall::Write(o.a())) };
    } else {
        js_cache::get_prop_hit(rt, cache, object)
    };
    if let Some(value) = hit {
        // SAFETY: verified destination.
        unsafe { st.w(o.a(), value) };
        return Ctl::Next;
    }
    generic!(st, o);
    if let Some((_, getter)) = js_cache::getter_hit(rt, cache, object) {
        // SAFETY: a version-matched property holds this one-argument getter. The instruction
        // has no extension; its return and exception continuations both point past the load.
        return unsafe { frame::enter_py_above(st, o, getter, &[object], AfterCall::Write(o.a())) };
    }
    if let Some(getter) = js_cache::class_getter_hit(cache, object) {
        let value = slow!(st, o, class_getter_load(st.th, getter, object));
        // SAFETY: verified destination, written only after a successful getter.
        unsafe { st.w(o.a(), value) };
        return Ctl::Next;
    }
    if let Some(descriptor) = js_cache::native_getter_hit(rt, cache, object) {
        let value = slow!(st, o, native_getter_load(st.th, descriptor, object));
        // SAFETY: verified destination, written only after a successful getter.
        unsafe { st.w(o.a(), value) };
        return Ctl::Next;
    }
    // SAFETY: live site; the hit had no visible effect on a miss.
    unsafe {
        quicken::miss(st.th, o.start(), &raw mut (*site).state);
        JS_GET_PROP(st, o)
    }
}

/// `JS_SET_PROP A, B, C`: `R[B].name = R[A]` with `name = attr[C]`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_SET_PROP(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands; the active frame roots its code and site.
    let (value, object, site, owner) = unsafe {
        (st.r(o.a()), st.r(o.b()), attr_site(st, o.c()), running_code(st))
    };
    let _ = slow!(st, o, set_prop_slow(st.th, owner, site, object, value));
    Ctl::Next
}

/// Guarded property overwrite of the current receiver's storage.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_SET_PROP_CACHED(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands, site and runtime.
    let (value, object, site, rt) = unsafe {
        (st.r(o.a()), st.r(o.b()), attr_site(st, o.c()), Rt::from_thread_ref(st.th))
    };
    // SAFETY: the running frame roots the attribute site.
    let cache = unsafe { &*site };
    let hit = if o.fast() {
        js_cache::set_prop_leaf(rt, cache, object, value)
    } else {
        js_cache::set_prop_hit(rt, cache, object, value)
    };
    if hit {
        return Ctl::Next;
    }
    generic!(st, o);
    // SAFETY: live site; neither a failed guard nor a leaf barrier bail has done a store.
    unsafe {
        quicken::miss(st.th, o.start(), &raw mut (*site).state);
        JS_SET_PROP(st, o)
    }
}

/// `JS_LOAD_METHOD A, B, C`: `R[A]` = the callable `R[B].name`, `R[A+2]` = its receiver or
/// `NO_SELF` (module docs).
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_LOAD_METHOD(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands and site.
    let (object, site, rt) = unsafe {
        (st.r(o.b()), attr_site(st, o.c()), Rt::from_thread_ref(st.th))
    };
    let state = unsafe { &raw mut (*site).state };
    let callable = if unsafe { (*state).counter } != 0
        && let Some(Some(callable)) = fast_own(rt, object, unsafe { (*site).name }, o.fast())
        && !js_runtime::proxy::is_proxy(rt, callable)
    {
        let receiver = if js_runtime::binds_receiver(callable) { object } else { Value::NO_SELF };
        // SAFETY: live site and verified F6 output.
        unsafe {
            let _ = quicken::due(state);
            st.w(o.a() + 2, receiver);
        }
        callable
    } else if !o.fast() && unsafe { (*state).counter } == quicken::DISABLED
        // SAFETY: the leaf does not publish, allocate on the guest heap or reenter.
        && let Some((callable, receiver)) = js_cache::load_named_method(unsafe { Rt::from_thread(st.th) }, object, unsafe { (*site).name })
    {
        // SAFETY: verified F6 output.
        unsafe { st.w(o.a() + 2, receiver) };
        callable
    } else {
        // SAFETY: the active frame roots the code and its site.
        let owner = unsafe { running_code(st) };
        let receiver = st.base.wrapping_add(o.a() + 2);
        slow!(st, o, load_method_slow(st.th, owner, site, object, receiver))
    };
    // SAFETY: verified destination; the slow path wrote the receiver on success.
    unsafe { st.w(o.a(), callable) };
    Ctl::Next
}

/// Guarded method load without a descriptor or prototype-chain lookup.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_LOAD_METHOD_CACHED(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands, site and runtime.
    let (object, site, rt) = unsafe {
        (st.r(o.b()), attr_site(st, o.c()), Rt::from_thread_ref(st.th))
    };
    // SAFETY: the running frame roots the attribute site.
    let cache = unsafe { &*site };
    let hit = if o.fast() {
        js_cache::load_method_mono(rt, cache, object)
    } else {
        js_cache::load_method_hit(rt, cache, object)
    };
    if let Some((callable, receiver)) = hit {
        // SAFETY: verified F6 output window.
        unsafe {
            st.w(o.a() + 2, receiver);
            st.w(o.a(), callable);
        }
        return Ctl::Next;
    }
    generic!(st, o);
    // SAFETY: live site and no writes on miss.
    unsafe {
        quicken::miss(st.th, o.start(), &raw mut (*site).state);
        JS_LOAD_METHOD(st, o)
    }
}

/// `JS_GET_ELEM A, B, C + X:I_ITEM`: `R[A] = R[B][R[C]]`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_GET_ELEM(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the X word is the verified item site; B and C are input registers.
    let (object, key, site, rt) = unsafe {
        let index = st.fetch().bits() as usize;
        (st.r(o.b()), st.r(o.c()), item_site(st, index), Rt::from_thread_ref(st.th))
    };
    let state = unsafe { &raw mut (*site).state };
    let value = if unsafe { (*state).counter } != 0
        && let Some(value) = fast_get_elem(rt, object, key, o.fast())
    {
        // SAFETY: live site.
        let _ = unsafe { quicken::due(state) };
        value
    } else {
        // SAFETY: the running frame roots the code and site.
        let owner = unsafe { running_code(st) };
        slow!(st, o, get_elem_slow(st.th, owner, site, object, key))
    };
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// Guarded computed-key load through an item site; consumes X only on a hit.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_GET_ELEM_CACHED(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands and X word.
    let (object, key, site) = unsafe {
        (st.r(o.b()), st.r(o.c()), item_site(st, (*st.pc).bits() as usize))
    };
    let rt = unsafe { Rt::from_thread_ref(st.th) };
    if let Some(value) = js_cache::get_elem(rt, unsafe { &*site }, object, key, o.fast()) {
        // SAFETY: consume X and write the verified destination.
        unsafe {
            let _ = st.fetch();
            st.w(o.a(), value);
        }
        return Ctl::Next;
    }
    generic!(st, o);
    // SAFETY: live site; the canonical body will consume X.
    unsafe {
        quicken::miss(st.th, o.start(), &raw mut (*site).state);
        JS_GET_ELEM(st, o)
    }
}

/// `JS_SET_ELEM A, B, C + X:I_ITEM`: `R[B][R[C]] = R[A]`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_SET_ELEM(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: X is the verified item site and A, B and C are input registers.
    let (value, object, key, site, rt) = unsafe {
        let index = st.fetch().bits() as usize;
        (
            st.r(o.a()), st.r(o.b()), st.r(o.c()), item_site(st, index),
            Rt::from_thread_ref(st.th),
        )
    };
    let state = unsafe { &raw mut (*site).state };
    if unsafe { (*state).counter } != 0
        && (js_cache::list_store(rt, object, key, value, o.fast())
            || (object.is_obj() && js_runtime::typed_array::indexed_set(&object, key, value)))
    {
        // SAFETY: live site. The store already succeeded without re-entering the VM.
        let _ = unsafe { quicken::due(state) };
        return Ctl::Next;
    }
    let owner = unsafe { running_code(st) };
    let _ = slow!(st, o, set_elem_slow(st.th, owner, site, object, key, value));
    Ctl::Next
}

/// Guarded computed-key store through an item site; consumes X only on a hit.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JS_SET_ELEM_CACHED(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified operands, X word and running thread.
    let (value, object, key, site, rt) = unsafe {
        (
            st.r(o.a()), st.r(o.b()), st.r(o.c()), item_site(st, (*st.pc).bits() as usize),
            Rt::from_thread_ref(st.th),
        )
    };
    if js_cache::set_elem(rt, unsafe { &*site }, object, key, value, o.fast()) {
        // SAFETY: the store succeeded; consume X without replay.
        let _ = unsafe { st.fetch() };
        return Ctl::Next;
    }
    generic!(st, o);
    // SAFETY: live site; canonical body reads the original X word.
    unsafe {
        quicken::miss(st.th, o.start(), &raw mut (*site).state);
        JS_SET_ELEM(st, o)
    }
}
