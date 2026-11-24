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
    NORMALIZED_PRODUCT => ("js_bigint_normalized_product", normalized_product, &[TH, VL, VL, VL], IrType::VAL, Effects::ALLOC),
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

/// Product followed by `% m` and `r < 0 ? m+r : r`. The optimizer replays at
/// the multiplication if this would omit an observable allocation or exception.
///
/// # Safety
/// The running trace has published `th` and guarded three JS BigInts.
unsafe extern "C" fn normalized_product(th: *mut Thread, a: Value, b: Value, m: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    if rt.heap().alloc_observed() {
        return Value::MISSING.to_bits();
    }
    if let Some(result) = objects::numeric::js_product_remainder::<true>(rt, a, b, m) {
        return allocated(rt, result);
    }
    // A trace can change widths or encounter a negative modulus. Keep using
    // the ordinary operators in that case; in particular, r + a negative m is
    // not Euclidean normalization. No coercion or user code can run here.
    let result = (|| {
        // SAFETY: all inputs, and both successful intermediate results, are JS BigInts.
        unsafe {
            // For equal operands use the checked square. If that hits the ** size
            // limit, replay: in particular a source `x*x` did not have that limit.
            let p = if a == b { js_runtime::js_bigint_square(rt, a)? }
                else { js_runtime::js_bigint_binary(rt, BinOp::Mul, a, b)? };
            let r = js_runtime::js_bigint_binary(rt, BinOp::Mod, p, m)?;
            if int::is_negative(r) { js_runtime::js_bigint_binary(rt, BinOp::Add, m, r) } else { Ok(r) }
        }
    })();
    match result {
        Ok(value) => value.to_bits(),
        Err(_) => {
            rt.clear_exception();
            Value::MISSING.to_bits()
        }
    }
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
