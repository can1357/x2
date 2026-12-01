//! Speculation on the divisor of `//` and `%` (jit.md §11 "Speculated divisors").
//!
//! A divisor that is not a constant of the trace is usually one of the program: a modulus
//! or a table size kept in a local, an attribute or a generator's frame. When its magnitude
//! is at least two at recording, the recorder guards the divisor's value and divides by the
//! constant, which FOLD turns into a mask (`%`) or a shift (`//`) for a power of two and a
//! multiplication by the reciprocal otherwise (`opt::fold`'s `emit_divmod`), with Python's
//! floor semantics for either sign of the dividend. In a loop the guard is invariant and
//! leaves the body; what remains is off the hardware divider, whose latency a loop-carried
//! chain such as a linear congruential generator's `seed = (seed * a + c) % m` pays in full.
//!
//! The guard's snapshot carries [`SNAP_SPECULATED`]. When exits through it turn hot the
//! divisor varies: the engine calls [`refuse`] with the instruction's address, and no later
//! recording of that instruction speculates; a root loop trace is recorded again once
//! (`Engine::exit`), so its body does not run through the failing guard and a side trace.

use std::cell::RefCell;
use std::collections::HashSet;

use abi::Value;

use super::{Insn, RecResult, Recorder};
use crate::ir::snap::SNAP_SPECULATED;
use crate::ir::{IrOp, IrRef, IrType};

/// Sites remembered at most: a hint table, so further sites just never speculate.
const REFUSED_MAX: usize = 4096;

thread_local! {
    /// Addresses of the `//` and `%` instructions whose divisor turned out to vary. A stale
    /// address (its code was freed) only costs the instruction now there the speculation.
    static REFUSED: RefCell<HashSet<usize>> = RefCell::new(HashSet::new());
}

/// Stops speculating on the divisor of the instruction at address `site`.
pub fn refuse(site: usize) {
    REFUSED.with(|refused| {
        let mut refused = refused.borrow_mut();
        if refused.len() < REFUSED_MAX {
            refused.insert(site);
        }
    });
}

/// Whether the instruction at address `site` may speculate (also the key filter of
/// `record::js`'s absent-key proof, and the inline hit of `record::access`'s counters).
pub(super) fn allowed(site: usize) -> bool {
    REFUSED.with(|refused| {
        let refused = refused.borrow();
        refused.len() < REFUSED_MAX && !refused.contains(&site)
    })
}

/// True when `r` is a value the trace loaded (through its type guard or a conversion), not
/// one it computed: an induction variable or an arithmetic result differs at every pass.
fn loaded(rec: &Recorder, mut r: IrRef) -> bool {
    loop {
        if r.is_const() {
            return false;
        }
        let ins = rec.ir.ins(r);
        match ins.op() {
            IrOp::CONV | IrOp::UNBOX => r = ins.ref1(),
            IrOp::SLOAD | IrOp::ALOAD | IrOp::ILOAD | IrOp::FLOAD | IrOp::XLOAD => return true,
            _ => return false,
        }
    }
}

/// The divisor `y` (an `int` ref whose value at recording is `value`) of the `//` or `%`
/// instruction `insn` (Python's, or JavaScript's integer `%`): the constant `value`, behind a
/// guard that `y` holds it, when `value` is at least two in magnitude and `y` is a loaded
/// value of a site not refused; else `y`.
pub(super) fn speculate(
    rec: &mut Recorder,
    insn: &Insn,
    y: IrRef,
    value: Value,
) -> RecResult<IrRef> {
    if !value.is_int() || y.is_const() || rec.ty(y) != IrType::INT {
        return Ok(y);
    }
    if value.as_int().unsigned_abs() < 2 {
        return Ok(y);
    }
    guard_loaded(rec, insn, y, value)
}

/// Whether `magnitude` is a finite power of two at least one (no subnormals).
pub(super) fn power_of_two(magnitude: f64) -> bool {
    magnitude >= 1.0 && magnitude.is_finite() && magnitude.to_bits() & ((1_u64 << 52) - 1) == 0
}

/// Emits `guard op a, b` under a snapshot of its own flagged [`SNAP_SPECULATED`] at the
/// current instruction: hot exits through it refuse the instruction's speculation and
/// record a root loop again ([`refuse`]).
pub(super) fn speculated_guard(rec: &mut Recorder, op: IrOp, a: IrRef, b: IrRef) -> RecResult<()> {
    rec.take_snapshot(rec.pc, SNAP_SPECULATED)?;
    rec.needsnap = false;
    rec.guard(op, a, b)?;
    rec.needsnap = true;
    Ok(())
}

/// Specializes a loaded numeric divisor after the caller checked that the proposed
/// remainder computation is exact for that divisor.
pub(super) fn guard_loaded(
    rec: &mut Recorder,
    insn: &Insn,
    y: IrRef,
    value: Value,
) -> RecResult<IrRef> {
    if y.is_const() || !loaded(rec, y) || !allowed(rec.code().at(insn.pc).addr()) {
        return Ok(y);
    }
    let constant = match rec.ty(y) {
        IrType::INT if value.is_int() => rec.kint(value.as_int())?,
        IrType::FLT if value.is_float() => rec.kflt(value.as_f64())?,
        IrType::FLT if value.is_int() => rec.kflt(value.as_int() as f64)?,
        _ => return Ok(y),
    };
    // The guard gets its own snapshot, which tells the engine what a hot exit means.
    speculated_guard(rec, IrOp::EQ, y, constant)?;
    Ok(constant)
}
