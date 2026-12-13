//! BigInt operations selected at record time, for JS BigInts and Python ints. Keeping the
//! operator constant through the native entry avoids repeatedly dispatching on it in the
//! scalar and limb paths.

use core::cell::{Cell, UnsafeCell};

use abi::{Thread, Value};
use objects::int::fused::{self, Compiled, Donors, Kernel, State};
use objects::{BinOp, int, numeric, to_abi};
use vm::js_runtime;

use super::{ALLOC_RAISE, Effects, IrType, TH, VL, allocated, runtime};
use crate::ir::ArgKind;

const PT: ArgKind = ArgKind::Ptr;

super::js_helpers!(bigint;
    ADD => ("js_bigint_add", binary::<{ BinOp::Add as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    SUB => ("js_bigint_sub", binary::<{ BinOp::Sub as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    MUL => ("js_bigint_mul", binary::<{ BinOp::Mul as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    MOD => ("js_bigint_mod", binary::<{ BinOp::Mod as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    SQUARE => ("js_bigint_square", square, &[TH, VL], IrType::VAL, ALLOC_RAISE),
    ADD_IF_NEGATIVE => ("js_bigint_add_if_negative", add_if_negative, &[TH, VL, VL], IrType::VAL, Effects::ALLOC),
    NORMALIZED_PRODUCT => ("js_bigint_normalized_product", normalized_product, &[TH, VL, VL, VL], IrType::VAL, Effects::ALLOC),
    INT_ADD => ("int_add", python::<{ BinOp::Add as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_SUB => ("int_sub", python::<{ BinOp::Sub as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_MUL => ("int_mul", python::<{ BinOp::Mul as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_FLOORDIV => ("int_floordiv", python::<{ BinOp::FloorDiv as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_MOD => ("int_mod", python::<{ BinOp::Mod as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_LSHIFT => ("int_lshift", python::<{ BinOp::LShift as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_RSHIFT => ("int_rshift", python::<{ BinOp::RShift as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_AND => ("int_and", python::<{ BinOp::And as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_XOR => ("int_xor", python::<{ BinOp::Xor as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_OR => ("int_or", python::<{ BinOp::Or as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_ORN => ("int_orn", python_orn::<false>, &[TH, VL, VL], IrType::VAL, Effects::ALLOC),
    INT_ANDN => ("int_andn", python_andn::<false>, &[TH, VL, VL], IrType::VAL, Effects::ALLOC),
    INT_LSHIFT_OR => ("int_lshift_or", python_lshift_or::<false>, &[TH, VL, VL, VL], IrType::VAL, Effects::ALLOC),
    INT_ADD_FRESH => ("int_add_fresh", python_fresh::<{ BinOp::Add as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_LSHIFT_FRESH => ("int_lshift_fresh", python_fresh::<{ BinOp::LShift as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_AND_FRESH => ("int_and_fresh", python_fresh::<{ BinOp::And as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_XOR_FRESH => ("int_xor_fresh", python_fresh::<{ BinOp::Xor as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_OR_FRESH => ("int_or_fresh", python_fresh::<{ BinOp::Or as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_ORN_FRESH => ("int_orn_fresh", python_orn::<true>, &[TH, VL, VL], IrType::VAL, Effects::ALLOC),
    INT_ANDN_FRESH => ("int_andn_fresh", python_andn::<true>, &[TH, VL, VL], IrType::VAL, Effects::ALLOC),
    INT_LSHIFT_OR_FRESH => ("int_lshift_or_fresh", python_lshift_or::<true>, &[TH, VL, VL, VL], IrType::VAL, Effects::ALLOC),
    INT_ADD_INPLACE => ("int_add_inplace", python_inplace::<{ BinOp::Add as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_LSHIFT_INPLACE => ("int_lshift_inplace", python_inplace::<{ BinOp::LShift as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_AND_INPLACE => ("int_and_inplace", python_inplace::<{ BinOp::And as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_XOR_INPLACE => ("int_xor_inplace", python_inplace::<{ BinOp::Xor as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_OR_INPLACE => ("int_or_inplace", python_inplace::<{ BinOp::Or as usize }>, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    INT_LSHIFT_OR_INPLACE => ("int_lshift_or_inplace", python_lshift_or_inplace, &[TH, VL, VL, VL], IrType::VAL, Effects::ALLOC),
    INT_MULMOD => ("int_mulmod", python_product_remainder, &[TH, VL, VL, VL], IrType::VAL, Effects::ALLOC),
    INT_FUSED1 => ("int_fused1", fused1, &[TH, VL, PT], IrType::PTR, Effects::ALLOC),
    INT_FUSED2 => ("int_fused2", fused2, &[TH, VL, VL, PT], IrType::PTR, Effects::ALLOC),
    INT_FUSED3 => ("int_fused3", fused3, &[TH, VL, VL, VL, PT], IrType::PTR, Effects::ALLOC),
    INT_FUSED4 => ("int_fused4", fused4, &[TH, VL, VL, VL, VL, PT], IrType::PTR, Effects::ALLOC),
    INT_FUSED5 => ("int_fused5", fused5, &[TH, VL, VL, VL, VL, VL, PT], IrType::PTR, Effects::ALLOC),
    INT_FUSED6 => ("int_fused6", fused6, &[TH, VL, VL, VL, VL, VL, VL, PT], IrType::PTR, Effects::ALLOC),
);

/// The fused-region helper taking `n` operands.
pub(crate) const fn int_fused(n: usize) -> Option<crate::ir::CallId> {
    Some(match n {
        1 => INT_FUSED1,
        2 => INT_FUSED2,
        3 => INT_FUSED3,
        4 => INT_FUSED4,
        5 => INT_FUSED5,
        6 => INT_FUSED6,
        _ => return None,
    })
}

/// Whether `id` is one of the fused-region helpers.
pub(crate) fn is_int_fused(id: u16) -> bool {
    (INT_FUSED1.0..=INT_FUSED6.0).contains(&id)
}

/// One fused big-int region of a trace (`opt::bigfuse`, jit-ir.md §2.1): its shape, the
/// limb loop generated for it, and what its last run handed back. The trace owns it; both
/// copies of the region (pre-roll and loop body) name it. The body copy names it with address
/// bit 0 set: it may then write output `o` into the storage of the value the last run handed
/// back as output `o` when bit `o` of `donate` is set (the optimizer proved that value dead
/// and unshared at the body copy and nothing else runs the region in between), or of the
/// value the run before the last handed back when bit `o` of `donate2` is set (dead from the
/// body copy on), and that run made the value for itself (`fused::run`).
#[derive(Debug)]
pub struct FusedSite {
    pub(crate) compiled: Compiled,
    kernel: Option<Kernel>,
    state: UnsafeCell<State>,
    pub(crate) donate: Cell<u8>,
    pub(crate) donate2: Cell<u8>,
    /// When `opt::bigfuse::drop_sunk_outputs` made this site in place of the planned one: the
    /// node of each planned output (a sunk output load keeps the planned output's offset)
    /// and the site that hands back the sunk outputs, which an exit runs to compute them
    /// again ([`run_exit`]) and the trace itself never runs.
    pub(crate) planned: Vec<u8>,
    pub(crate) exit: Option<std::rc::Rc<FusedSite>>,
}

impl FusedSite {
    /// Reports the values the site's last two runs handed back: the loop body's next run may
    /// take their storage (see [`fused`]), so the collector must not reclaim them before,
    /// whatever the trace still holds.
    pub(crate) fn report(&self, roots: &mut gc::Roots<'_>) {
        // SAFETY: collections run at safepoints; a run in progress writes the state only after
        // its last allocation.
        let state = unsafe { &*self.state.get() };
        roots.values(&state.out);
        roots.values(&state.prev_out);
    }

    pub(crate) fn new(compiled: Compiled) -> Self {
        Self::with_exit(compiled, Vec::new(), None)
    }

    /// A site standing for a planned one (see [`Self::planned`]).
    pub(crate) fn with_exit(compiled: Compiled, planned: Vec<u8>, exit: Option<std::rc::Rc<FusedSite>>) -> Self {
        let kernel = crate::bigfuse::kernel(&compiled.shape);
        Self {
            compiled,
            kernel,
            state: UnsafeCell::new(State::new()),
            donate: Cell::new(0),
            donate2: Cell::new(0),
            planned,
            exit,
        }
    }
}

/// A fused region's result: the address of its outputs, or null (nothing pending) to replay
/// the original operations at the region's first one.
///
/// # Safety
/// The trace published `th`; `site` is a live [`FusedSite`] address (bit 0: the body copy);
/// the values are live and rooted; a donated value is dead (see [`FusedSite`]).
unsafe fn fused(th: *mut Thread, site: usize, args: &[Value]) -> *const Value {
    // SAFETY: caller contract.
    let site_ref = unsafe { &*((site & !1) as *const FusedSite) };
    let donors = if site & 1 != 0 {
        Donors { tagged: true, last: site_ref.donate.get(), before: site_ref.donate2.get() }
    } else {
        Donors::default()
    };
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    // SAFETY: only this helper touches the state, never re-entrantly.
    let state = unsafe { &mut *site_ref.state.get() };
    // SAFETY: the site roots `state.out`; the donated values are dead (caller contract).
    if unsafe { fused::run(rt, &site_ref.compiled, site_ref.kernel, state, donors, args) } {
        state.out.as_ptr()
    } else {
        core::ptr::null()
    }
}

/// Runs the exit site `site` ([`FusedSite::exit`], never run by trace code, so never a donor)
/// once on `args` for an exit: its outputs, or `None` when the region declines (the caller
/// computes the values another way).
///
/// # Safety
/// `th` is the running thread at an exit; the values are live exact ints, rooted by the
/// caller; `site` is an exit site.
pub(crate) unsafe fn run_exit(th: *mut Thread, site: &FusedSite, args: &[Value]) -> Option<[Value; fused::MAX_OUTPUTS]> {
    // SAFETY: caller contract; untagged: nothing donated.
    let out = unsafe { fused(th, core::ptr::from_ref(site) as usize, args) };
    // SAFETY: a non-null result is the site's output block.
    (!out.is_null()).then(|| unsafe { *out.cast::<[Value; fused::MAX_OUTPUTS]>() })
}

macro_rules! fused_arity {
    ($($name:ident($($arg:ident),+);)+) => {$(
        /// # Safety
        /// See [`fused`].
        unsafe extern "C" fn $name(th: *mut Thread, $($arg: Value,)+ site: usize) -> *const Value {
            // SAFETY: caller contract.
            unsafe { fused(th, site, &[$($arg),+]) }
        }
    )+};
}

fused_arity! {
    fused1(a);
    fused2(a, b);
    fused3(a, b, c);
    fused4(a, b, c, d);
    fused5(a, b, c, d, e);
    fused6(a, b, c, d, e, f);
}

/// The Python operator for one integer kernel (`NUM_ARITH`'s contract, operator fixed):
/// two ints straight to the kernel, other operands through `num_arith`.
///
/// # Safety
/// The trace published `th`; `a` and `b` are live values.
unsafe extern "C" fn python<const OP: usize>(th: *mut Thread, a: Value, b: Value) -> u64 {
    let int = |v: Value| v.is_int() || v.is_bigint();
    if int(a) && int(b) {
        // SAFETY: caller contract.
        let rt = unsafe { runtime(th) };
        return match const { BinOp::ALL[OP] } {
            BinOp::And => numeric::exact_int_and_abi(rt, a, b),
            BinOp::Or => numeric::exact_int_or_abi(rt, a, b),
            BinOp::Xor => numeric::exact_int_xor_abi(rt, a, b),
            BinOp::LShift => numeric::exact_int_lshift_abi(rt, a, b),
            BinOp::RShift => numeric::exact_int_rshift_abi(rt, a, b),
            BinOp::Add => numeric::exact_int_add_abi(rt, a, b),
            BinOp::Sub => numeric::exact_int_sub_abi(rt, a, b),
            op => to_abi(numeric::int_binary(rt, op, a, b)),
        };
    }
    // SAFETY: caller contract; `OP` indexes `BinOp::ALL`.
    unsafe { super::num_arith(th, a, b, OP as u32) }
}

/// Fresh-allocating Python binary operator: never returns `a` or `b` as an aliased
/// `>= 3`-limb inline magnitude, guaranteeing exclusive ownership for an in-place consumer.
/// Non-exact-int operands (`bool`, `float`, `int` subclasses, custom objects) return
/// `UNBOUND` with no pending exception so the trace exits and replays the original bytecode.
///
/// # Safety
/// The trace published `th`; `a` and `b` are live values.
unsafe extern "C" fn python_fresh<const OP: usize>(th: *mut Thread, a: Value, b: Value) -> u64 {
    let int = |v: Value| v.is_int() || v.is_bigint();
    if !int(a) || !int(b) {
        return Value::UNBOUND.to_bits();
    }
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    match const { BinOp::ALL[OP] } {
        BinOp::And => numeric::exact_int_and_fresh_abi(rt, a, b),
        BinOp::Or => numeric::exact_int_or_fresh_abi(rt, a, b),
        BinOp::Xor => numeric::exact_int_xor_fresh_abi(rt, a, b),
        BinOp::LShift => numeric::exact_int_lshift_fresh_abi(rt, a, b),
        BinOp::Add => numeric::exact_int_add_fresh_abi(rt, a, b),
        _ => unreachable!("unsupported python_fresh op"),
    }
}

/// In-place Python binary operator reusing `dst`'s allocated slot when `dst` is an
/// exclusively owned inline magnitude. Falls back to fresh allocation otherwise.
/// Non-exact-int operands return `UNBOUND` without mutating `dst` so the trace exits and
/// replays the original bytecode (preserving operand order in errors and avoiding `bool`
/// identity aliasing from `num_arith`).
///
/// # Safety
/// The trace published `th`, `dst` is exclusively owned by this consumer (no other live
/// reference or post-call snapshot), and `other` is live.
unsafe extern "C" fn python_inplace<const OP: usize>(
    th: *mut Thread,
    dst: Value,
    other: Value,
) -> u64 {
    let int = |v: Value| v.is_int() || v.is_bigint();
    if !int(dst) || !int(other) {
        return Value::UNBOUND.to_bits();
    }
    // SAFETY: caller contract guarantees `th` is published and `dst` is exclusively owned.
    let rt = unsafe { runtime(th) };
    unsafe {
        match const { BinOp::ALL[OP] } {
            BinOp::And => numeric::exact_int_and_inplace_abi(rt, dst, other),
            BinOp::Or => numeric::exact_int_or_inplace_abi(rt, dst, other),
            BinOp::Xor => numeric::exact_int_xor_inplace_abi(rt, dst, other),
            BinOp::LShift => numeric::exact_int_lshift_inplace_abi(rt, dst, other),
            BinOp::Add => numeric::exact_int_add_inplace_abi(rt, dst, other),
            _ => unreachable!("unsupported python_inplace op"),
        }
    }
}

/// Fused Python `a | ~b` when `~b`'s only use is this `|`: avoids allocating `~b`.
/// Returns `UNBOUND` (with no pending exception) to replay from `~b` on non-exact operands,
/// allocation observers, or allocation errors.
///
/// # Safety
/// The trace published `th`; `a` and `b` are live values.
unsafe extern "C" fn python_orn<const FRESH: bool>(th: *mut Thread, a: Value, b: Value) -> u64 {
    let int = |v: Value| v.is_int() || v.is_bigint();
    if !int(a) || !int(b) {
        return Value::UNBOUND.to_bits();
    }
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    if rt.heap().alloc_observed() {
        return Value::UNBOUND.to_bits();
    }
    if FRESH {
        numeric::exact_int_orn_fresh_abi(rt, a, b)
    } else {
        numeric::exact_int_orn_abi(rt, a, b)
    }
}

/// Fused Python `a & ~b` when `~b`'s only use is this `&`: avoids allocating `~b`.
/// Returns `UNBOUND` (with no pending exception) to replay from `~b` on non-exact operands,
/// allocation observers, or allocation errors.
///
/// # Safety
/// The trace published `th`; `a` and `b` are live values.
unsafe extern "C" fn python_andn<const FRESH: bool>(th: *mut Thread, a: Value, b: Value) -> u64 {
    let int = |v: Value| v.is_int() || v.is_bigint();
    if !int(a) || !int(b) {
        return Value::UNBOUND.to_bits();
    }
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    if rt.heap().alloc_observed() {
        return Value::UNBOUND.to_bits();
    }
    if FRESH {
        numeric::exact_int_andn_fresh_abi(rt, a, b)
    } else {
        numeric::exact_int_andn_abi(rt, a, b)
    }
}

/// Fused Python `(x << k) | y` when `x << k`'s only use is this `|`: avoids allocating the
/// intermediate shifted integer. Returns `UNBOUND` (with no pending exception) to replay
/// from `x << k` on non-exact operands, negative shift counts, allocation observers, or errors.
///
/// # Safety
/// The trace published `th`; `x`, `k`, and `y` are live values.
unsafe extern "C" fn python_lshift_or<const FRESH: bool>(
    th: *mut Thread,
    x: Value,
    k: Value,
    y: Value,
) -> u64 {
    let int = |v: Value| v.is_int() || v.is_bigint();
    if !int(x) || !int(k) || !int(y) {
        return Value::UNBOUND.to_bits();
    }
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    if rt.heap().alloc_observed() {
        return Value::UNBOUND.to_bits();
    }
    if FRESH {
        numeric::exact_int_lshift_or_fresh_abi(rt, x, k, y)
    } else {
        numeric::exact_int_lshift_or_abi(rt, x, k, y)
    }
}

/// In-place fused Python `(dst << k) | y` reusing `dst`'s allocated slot when exclusively owned.
///
/// # Safety
/// The trace published `th`, `dst` is exclusively owned by this consumer, and `k`, `y` are live.
unsafe extern "C" fn python_lshift_or_inplace(
    th: *mut Thread,
    dst: Value,
    k: Value,
    y: Value,
) -> u64 {
    let int = |v: Value| v.is_int() || v.is_bigint();
    if !int(dst) || !int(k) || !int(y) {
        return Value::UNBOUND.to_bits();
    }
    // SAFETY: caller contract guarantees `th` is published and `dst` is exclusively owned.
    let rt = unsafe { runtime(th) };
    if rt.heap().alloc_observed() {
        return Value::UNBOUND.to_bits();
    }
    unsafe { numeric::exact_int_lshift_or_inplace_abi(rt, dst, k, y) }
}

/// Python's `(a * b) % m` (or `a ** 2 % m` with `b` = `a`) for a product whose only use is the
/// remainder: four-limb operands by `2^256 - c` without allocating the product, other ints
/// through both operators. `MISSING` (nothing pending) replays at the product: an operand
/// that is not an exact int or bool, `ZeroDivisionError` or `MemoryError`.
///
/// # Safety
/// The trace published `th`; the values are live.
unsafe extern "C" fn python_product_remainder(
    th: *mut Thread,
    a: Value,
    b: Value,
    m: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    if !rt.heap().alloc_observed()
        && let Some(result) = numeric::product_remainder(rt, a, b, m)
    {
        return allocated(rt, result);
    }
    if ![a, b, m].iter().all(|v| v.is_int_or_bool() || v.is_bigint()) {
        return Value::MISSING.to_bits();
    }
    let product = numeric::int_binary(rt, BinOp::Mul, a, b);
    match product.and_then(|p| numeric::int_binary(rt, BinOp::Mod, p, m)) {
        Ok(value) => value.to_bits(),
        Err(_) => {
            rt.clear_exception();
            Value::MISSING.to_bits()
        }
    }
}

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
