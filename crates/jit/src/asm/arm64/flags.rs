//! Condition-flag reuse between compares of one operand pair.
//!
//! A fused `SELECT` and a materialized `CMPxx` each emit `cmp`/`fcmp` of their operands.
//! When an earlier compare of the same pair (either way round) set the flags and nothing in
//! between can change them, the later one only reads them. Code between two compares is
//! known only by IR opcode before the backward pass, so a forward pre-pass ([`links`]) chains
//! each candidate to the previous compare of its pair through a run of instructions whose
//! lowering never writes NZCV ([`keeps_flags`]); register allocation adds only loads, stores
//! and constant moves, which leave them alone. Every compare of a run is emitted the way
//! round the run's first one is, so a reader knows the flags' orientation whichever compare
//! of the run sets them; it reads them when one is sure to be assembled ([`flags_ready`]).

use super::{Cx, konst};
use crate::ir::ops::{XLOAD_VALUE, conv_dst, conv_src};
use crate::ir::nan::Payloads;
use crate::ir::{IrBuf, IrIns, IrOp, IrRef, IrType, RID_SINK, RID_SUNK};

/// An instruction's place in a run of compares of one operand pair.
#[derive(Clone, Copy, Default, Debug)]
pub(super) struct FlagLink {
    /// The previous compare of the run (`0` for the first and for non-members).
    pub pred: u16,
    /// This compare's operands are the run's the other way round.
    pub swapped: bool,
}

/// The operands `cmp x, y` / `fcmp x, y` that a fused or materialized compare `cmp` with
/// predicate `op` compares, and its predicate on them: a float zero on the left moves right
/// (`fcmp x, #0.0`, the predicate swapped).
pub(super) fn fused_operands(ir: &IrBuf, cmp: IrIns, op: IrOp) -> (IrRef, IrRef, IrOp) {
    let (x, y) = (cmp.ref1(), cmp.ref2());
    if ir.ty(x).is_fp() && konst(ir, x) == Some(0) && konst(ir, y) != Some(0) {
        (y, x, op.swapped().unwrap_or(op))
    } else {
        (x, y, op)
    }
}

/// The condition of a `SELECT` that its lowering fuses: a `CMPxx` above `floor` (the
/// assembler's `fuseref`: a loop body does not recompute pre-roll compares) and not a
/// loop-carried one, whose operands' registers hold other iterations' values.
pub(super) fn fused_condition(ir: &IrBuf, select: IrIns, floor: IrRef) -> Option<(IrIns, IrOp)> {
    let cond = select.ref1();
    if cond.is_const() || cond <= floor || ir.ty(cond).is_phi() {
        return None;
    }
    let cmp = ir.ins(cond);
    Some((cmp, cmp.op().predicate()?))
}

/// The pair whose flags `ins` leaves when it is assembled: `(float, x, y, always)`, with
/// `always` for a guard (assembled whether or not its result is used).
/// `floor` is the `fuseref` in effect at `ins`.
fn sets_flags(ir: &IrBuf, ins: IrIns, floor: IrRef) -> Option<(bool, IrRef, IrRef, bool)> {
    let op = ins.op();
    let (x, y, always) = if op == IrOp::SELECT {
        let (cmp, predicate) = fused_condition(ir, ins, floor)?;
        let (x, y, _) = fused_operands(ir, cmp, predicate);
        (x, y, false)
    } else if let Some(predicate) = op.predicate() {
        let (x, y, _) = fused_operands(ir, ins, predicate);
        (x, y, false)
    } else if op.is_compare() && ins.t.is_guard() && ir.ty(ins.ref1()).is_fp() {
        // `compare` emits `fcmp a, b` (or `fcmp a, #0.0`) as written.
        (ins.ref1(), ins.ref2(), true)
    } else {
        return None;
    };
    Some((ir.ty(x).is_fp(), x, y, always))
}

/// True when the arm64 lowering of `ins` never writes NZCV (conservative: anything not
/// listed may). `nan` tells which floats may carry a NaN payload.
fn keeps_flags(ir: &IrBuf, nan: &Payloads, ins: IrIns) -> bool {
    let t = ins.t;
    if t.is_guard() {
        return false;
    }
    match ins.op() {
        IrOp::NOP | IrOp::CARG => true,
        IrOp::ADD | IrOp::SUB | IrOp::MUL => true,
        IrOp::DIV | IrOp::NEG | IrOp::ABS => t.is_fp(),
        // `ldr s` or `fmov s, w`, then `fcvt` (a NaN keeps its payload).
        IrOp::FPMATH | IrOp::F32UNPACK => true,
        // `fcvt`, `fmov`, unless a payload NaN is canonicalized (`fcmp`, `b.vc`).
        IrOp::F32PACK => !nan.may(ins.ref1()),
        IrOp::BSHL | IrOp::BSHR | IrOp::BSAR | IrOp::BSWAP => true,
        IrOp::AREF | IrOp::FREF | IrOp::IREF => true,
        IrOp::CONV => matches!(
            (conv_src(ins.op2).base(), conv_dst(ins.op2).base()),
            (IrType::INT | IrType::I64, IrType::FLT | IrType::I64)
                | (
                    IrType::I64 | IrType::BOOL | IrType::I32 | IrType::U32 | IrType::U16 | IrType::U8,
                    IrType::INT
                )
        ),
        // A raw integer or binary64 load is one `ldr` (`Value` loads may unbox).
        IrOp::XLOAD => (t.is_raw_int() || t.base() == IrType::FLT) && ins.op2 & XLOAD_VALUE == 0,
        // A raw integer store is one `str` (float and value stores may canonicalize or box).
        IrOp::XSTORE | IrOp::XASTORE => ir.ty(ins.ref2()).is_raw_int(),
        _ => false,
    }
}

/// The flag runs of a trace, indexed by instruction number ([`IrRef::ins_number`]): walking
/// forward, a compare whose pair the last flag-setting instruction compared (either way round)
/// links to it; an instruction whose code may write the flags ends the run. A guard always
/// starts a run (it is emitted as written, so it cannot follow another's orientation).
pub(super) fn links(ir: &IrBuf, nan: &Payloads) -> Vec<FlagLink> {
    let mut links = vec![FlagLink::default(); usize::from(ir.nins().ins_number())];
    // The last compare of the current run and the run's pair, in the run's orientation.
    let mut last: Option<(IrRef, bool, IrRef, IrRef)> = None;
    // The `LOOP`, once passed: the body's `fuseref`.
    let mut floor = IrRef(0);
    for r in ir.inst_refs() {
        let ins = ir.ins(r);
        if ir.sink_tags && matches!(ins.r(), RID_SINK | RID_SUNK) {
            continue;
        }
        if ins.op() == IrOp::LOOP {
            floor = r;
        }
        let Some((fp, x, y, always)) = sets_flags(ir, ins, floor) else {
            if !keeps_flags(ir, nan, ins) {
                last = None;
            }
            continue;
        };
        let (pred, swapped) = match last {
            Some((pred, run_fp, a, b)) if !always && run_fp == fp && (a, b) == (x, y) => (pred, false),
            Some((pred, run_fp, a, b)) if !always && run_fp == fp && (a, b) == (y, x) => (pred, true),
            _ => (IrRef(0), false),
        };
        links[usize::from(r.ins_number())] = FlagLink { pred: pred.0, swapped };
        let (a, b) = if swapped { (y, x) } else { (x, y) };
        last = Some((r, fp, a, b));
    }
    links
}

/// The link of compare `r` (default when the pre-pass did not see it).
pub(super) fn link(cx: &Cx<'_, '_>, r: IrRef) -> FlagLink {
    cx.be.flag_links.get(usize::from(r.ins_number())).copied().unwrap_or_default()
}

/// True when an earlier compare of `r`'s run is sure to be assembled: a guard, or a
/// compare whose result a later instruction already allocated. Nothing but compares of the
/// same pair runs between it and `r`, so the flags hold that pair here.
pub(super) fn flags_ready(cx: &Cx<'_, '_>, r: IrRef) -> bool {
    let mut p = link(cx, r).pred;
    while p != 0 {
        let at = IrRef(p);
        if cx.ir.ins(at).t.is_guard() || cx.used(at) {
            return true;
        }
        p = link(cx, at).pred;
    }
    false
}
