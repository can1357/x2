//! JavaScript `BigInt` operators on values beyond a machine word (`record::js::bigint`): the
//! trace keeps word-sized `BigInt`s unboxed and calls these for the rest.

use abi::{Thread, Value};
use objects::compare::RichOp;
use objects::{int, to_abi};
use vm::VmThread;

use super::{ALLOC_RAISE, ArgKind, Effects, IrType, RICH_OPS, TH, VL};

super::js_helpers!(bigints;
    /// `a op b` (`op` a `JS_OP_*` arithmetic or bitwise selector) of two `BigInt`s: the
    /// result, `ERR` with the exception pending (a `RangeError`), or `UNBOUND` when an
    /// operand is not a `BigInt` (nothing happened).
    JS_BIGINT_BINARY => ("js_bigint_binary", binary, &[TH, VL, VL, ArgKind::I64], IrType::VAL, ALLOC_RAISE),
    /// `op a` (`op` a `JS_UNARY_*` selector: `-`, `~`, `++`, `--`) of a `BigInt`: the
    /// result, `ERR` with the exception pending, or `UNBOUND` when `a` is not a `BigInt`.
    JS_BIGINT_UNARY => ("js_bigint_unary", unary, &[TH, VL, ArgKind::I64], IrType::VAL, ALLOC_RAISE),
    /// `a op b` (`op` indexes [`RICH_OPS`]) of two `BigInt`s: `True` or `False`, or
    /// `UNBOUND` when an operand is not a `BigInt`. Pure.
    JS_BIGINT_COMPARE => ("js_bigint_compare", compare, &[VL, VL, ArgKind::I32], IrType::VAL, Effects::PURE),
);

/// True for a JavaScript `BigInt` (the one integer storage without Python `int` ancestry).
fn bigint(value: Value) -> bool {
    int::js_object(value).is_some()
}

/// [`JS_BIGINT_BINARY`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn binary(th: *mut Thread, a: Value, b: Value, op: i64) -> u64 {
    if !(bigint(a) && bigint(b)) {
        return Value::UNBOUND.to_bits();
    }
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    // Two `BigInt`s convert to themselves: the operator runs no user code.
    to_abi(vm::js_runtime::js_binop_slow(vm, op as u32, a, b))
}

/// [`JS_BIGINT_UNARY`].
///
/// # Safety
/// As [`binary`].
unsafe extern "C" fn unary(th: *mut Thread, a: Value, op: i64) -> u64 {
    if !bigint(a) {
        return Value::UNBOUND.to_bits();
    }
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    to_abi(vm::js_runtime::js_unary_slow(vm, op as u32, a))
}

/// [`JS_BIGINT_COMPARE`].
extern "C" fn compare(a: Value, b: Value, op: u32) -> u64 {
    let op: Option<RichOp> = RICH_OPS.get(op as usize).copied();
    op.and_then(|op| vm::js_runtime::js_compare_bigints(a, b, op))
        .map_or(Value::UNBOUND, Value::from_bool)
        .to_bits()
}
