//! BigInt operations selected at record time. Keeping the operator constant through
//! the native entry avoids repeatedly dispatching on it in the scalar and limb paths.

use abi::{Thread, Value};
use objects::{BinOp, int, to_abi};
use vm::js_runtime;

use super::{ALLOC_RAISE, Effects, IrType, TH, VL, allocated, runtime};

super::js_helpers!(bigint;
    ADD => ("js_bigint_add", binary::<{ BinOp::Add as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    SUB => ("js_bigint_sub", binary::<{ BinOp::Sub as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    MUL => ("js_bigint_mul", binary::<{ BinOp::Mul as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    MOD => ("js_bigint_mod", binary::<{ BinOp::Mod as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    SQUARE => ("js_bigint_square", square, &[TH, VL], IrType::VAL, ALLOC_RAISE),
    ADD_IF_NEGATIVE => ("js_bigint_add_if_negative", add_if_negative, &[TH, VL, VL], IrType::VAL, Effects::ALLOC),
);

/// # Safety
/// The trace published `th` and guarded both JS BigInt operands.
unsafe extern "C" fn binary<const OP: usize>(th: *mut Thread, a: Value, b: Value) -> u64 {
    // SAFETY: caller contract.
    to_abi(unsafe { js_runtime::js_bigint_binary(runtime(th), BinOp::ALL[OP], a, b) })
}

/// # Safety
/// The trace published `th` and guarded `a` as a JS BigInt; the exponent is `2n`.
unsafe extern "C" fn square(th: *mut Thread, a: Value) -> u64 {
    // SAFETY: caller contract.
    to_abi(unsafe { js_runtime::js_bigint_square(runtime(th), a) })
}

/// # Safety
/// The trace published `th` and guarded both JS BigInts. On failure it replays
/// the branch, so a failed addition raises at its original PC, not at the test.
unsafe extern "C" fn add_if_negative(th: *mut Thread, r: Value, b: Value) -> u64 {
    if !int::is_negative(r) {
        return r.to_bits();
    }
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    // SAFETY: both operands are guarded JS BigInts.
    let result = unsafe { js_runtime::js_bigint_binary(rt, BinOp::Add, b, r) };
    allocated(rt, result)
}
