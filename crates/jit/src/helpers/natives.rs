//! Direct trace entries for exact native JavaScript builtins.

use abi::{Thread, Value};
use objects::to_abi;
use objects::tuple::{self, Tuple};
use objects::Gc;
use vm::js_runtime::{JsLeaf, js_to_number};

use super::{ALLOC_RAISE, ArgKind, Effects, IrType, TH, VL, runtime};

super::js_helpers!(natives;
    /// Fixed-arity math, string, and read-only array/object operations.
    JS_LEAF => ("js_leaf", fixed, &[TH, ArgKind::I64, VL, VL, VL], IrType::VAL, ALLOC_RAISE),
    /// Floor, ceiling, truncation and fround on checked number arguments.
    JS_NUMERIC_LEAF => ("js_numeric_leaf", numeric, &[ArgKind::I64, ArgKind::F64], IrType::VAL, Effects::PURE),
    /// Count the leading zeroes of the low 32 bits.
    JS_CLZ32 => ("js_clz32", clz32, &[ArgKind::I64], IrType::I64, Effects::PURE),
    /// A double Math.min/Math.max reduction step, preserving NaN and signed zero.
    JS_EXTREME_STEP => ("js_extreme_step", extreme_step, &[ArgKind::I64, ArgKind::F64, ArgKind::F64],
        IrType::FLT, Effects::PURE),
    /// Exact array pop, including an empty array's `undefined` result.
    JS_ARRAY_POP => ("js_array_pop", pop, &[TH, VL], IrType::VAL, Effects::STORE.with(Effects::STORE_LIST)),
    /// Map.get/has and Set.has, probing the private SameValueZero table without callbacks.
    JS_COLLECTION_READ => ("js_collection_read", fixed, &[TH, ArgKind::I64, VL, VL, VL], IrType::VAL, Effects::LOAD),
    /// Map.set and Set.add, mutating only the private collection table.
    JS_COLLECTION_STORE => ("js_collection_store", fixed, &[TH, ArgKind::I64, VL, VL, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE).with(Effects::STORE_DICT)),
    /// Set.delete, without an allocation even when the key is missing.
    JS_COLLECTION_DELETE => ("js_collection_delete", fixed, &[TH, ArgKind::I64, VL, VL, VL], IrType::VAL,
        Effects::STORE.with(Effects::STORE_DICT)),
    /// Array.push of zero to three explicit arguments.
    JS_ARRAY_PUSH => ("js_array_push", push, &[TH, ArgKind::I64, VL, VL, VL, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE).with(Effects::STORE_LIST)),
    /// Math.min/max of up to three arguments having no user coercion.
    JS_EXTREME => ("js_extreme", extreme, &[TH, ArgKind::I64, ArgKind::I64, VL, VL, VL], IrType::VAL, ALLOC_RAISE),
    /// An array push of more arguments than fit the helper ABI.
    JS_ARRAY_PUSH_PACKED => ("js_array_push_packed", packed, &[TH, ArgKind::I64, VL, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE).with(Effects::STORE_LIST)),
    /// ToNumber of a checked primitive, or an exception (an overflowing Python bigint).
    JS_PRIMITIVE_NUMBER => ("js_primitive_number", primitive_number, &[TH, VL], IrType::VAL, ALLOC_RAISE),
);

/// The trace holds the native arguments live and publishes its state for allocating entries.
unsafe extern "C" fn fixed(
    th: *mut Thread,
    leaf: JsLeaf,
    receiver: Value,
    a0: Value,
    a1: Value,
) -> u64 {
    // SAFETY: the running trace owns `th`; it emitted a valid `JsLeaf`.
    let rt = unsafe { runtime(th) };
    to_abi(leaf.run(rt, receiver, a0, a1))
}

extern "C" fn numeric(leaf: JsLeaf, a0: f64) -> u64 {
    leaf.run_numeric(a0).to_bits()
}

extern "C" fn clz32(value: i64) -> i64 {
    i64::from((value as u32).leading_zeros())
}

extern "C" fn extreme_step(leaf: JsLeaf, best: f64, value: f64) -> f64 {
    leaf.extreme_step(best, value)
}

unsafe extern "C" fn pop(th: *mut Thread, receiver: Value) -> u64 {
    // SAFETY: same contract as `fixed`.
    unsafe { fixed(th, JsLeaf::ArrayPop, receiver, Value::UNDEFINED, Value::UNDEFINED) }
}

unsafe extern "C" fn push(
    th: *mut Thread,
    count: i64,
    receiver: Value,
    a0: Value,
    a1: Value,
    a2: Value,
) -> u64 {
    // SAFETY: same contract as `fixed`.
    let rt = unsafe { runtime(th) };
    let args = [a0, a1, a2];
    to_abi(JsLeaf::ArrayPush.run_variadic(rt, receiver, &args[..count as usize]))
}

unsafe extern "C" fn extreme(
    th: *mut Thread,
    leaf: JsLeaf,
    count: i64,
    a0: Value,
    a1: Value,
    a2: Value,
) -> u64 {
    // SAFETY: same contract as `fixed`.
    let rt = unsafe { runtime(th) };
    let args = [a0, a1, a2];
    to_abi(leaf.run_variadic(rt, Value::NONE, &args[..count as usize]))
}

unsafe extern "C" fn primitive_number(th: *mut Thread, value: Value) -> u64 {
    // SAFETY: same contract as `fixed`. The trace has guarded a JS primitive.
    let rt = unsafe { runtime(th) };
    to_abi(js_to_number(rt, value).map(Value::from_f64))
}

unsafe extern "C" fn packed(th: *mut Thread, leaf: JsLeaf, receiver: Value, args: Value) -> u64 {
    // SAFETY: same contract as `fixed`. The trace passes a fresh rooted exact tuple.
    let rt = unsafe { runtime(th) };
    let args = Gc::<Tuple>::exact(args).expect("JS leaf argument pack");
    to_abi(leaf.run_variadic(rt, receiver, tuple::as_slice(&args)))
}
