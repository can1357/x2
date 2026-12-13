//! AArch64 NEON lowering for [`crate::opt::vector::MapPlan`].
//!
//! Expands `advance = ADD(prev, delta)` in place at reverse assembly time for both
//! `Float64Array` (`f64x2x2`, VF=2 IC=2) and `Int32Array`/`Uint32Array` (`w32x4`, VF=4 IC=1)
//! maps with 0–2 read streams, 1 write stream, per-view private backing checks, disjoint-or-
//! identical byte-span checks, optional uniform broadcasts, optional `i + lane` ramp, and
//! bounded per-chunk `TH_POLL` checks.

use isa::arm64::{
    self as enc, AddSub, Addr, Cond, CondSel, FpMem, Fpr, Gpr, IntMem, MoveWide, Shift, VecBin,
    VecElem, VecShiftImm, VecUn, Width,
};
use vm::js_runtime::buffers::BackingCell;

use super::{Cx, FPRS, GPRS, TH, TH_POLL, TMP, TMP2, asm_error, fpr, gpr};
use crate::asm::{AsmError, Reg, has_reg};
use crate::ir::{Field, IrRef};
use crate::opt::vector::{
    Alias, ElemMode, MAX_NODES, MAX_READS, MAX_UNIFORMS, MapPlan, Node, Reject, VecBinOp,
    VecShiftOp, VecUnOp, VectorStatus,
};

// Verify scaled load/store alignment rules.
const _: () = assert!(BackingCell::EXPORT_COUNT_OFFSET % 8 == 0);
const _: () = assert!(Field::JsTaLength.offset() % 8 == 0);
const _: () = assert!(Field::JsTaCell.offset() % 8 == 0);
const _: () = assert!(Field::JsTaByteEnd.offset() % 8 == 0);
const _: () = assert!(Field::BackingByteLen.offset() % 8 == 0);

/// Conservative minimum buffer room before emitting a multi-stream vector macro.
const MIN_BUFFER_BYTES: usize = 560;
const MAX_TEMP_SLOTS: usize = 8;

/// Virtual register assignment for each DAG node.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum VSlot {
    Temp(u8),
    Uniform(u8),
    Ramp,
}

/// Precomputed register schedule over `plan.nodes[..plan.node_count]`.
struct DagSchedule {
    slot: [VSlot; MAX_NODES],
    peak_temps: u8,
}

fn schedule_dag(plan: &MapPlan) -> Option<DagSchedule> {
    let n = usize::from(plan.node_count);
    let mut last_use = [0_usize; MAX_NODES];
    for (i, node) in plan.nodes[..n].iter().enumerate() {
        match *node {
            Node::Un { a, .. } | Node::ShiftImm { a, .. } => {
                last_use[usize::from(a)] = i;
            }
            Node::Bin { a, b, .. } => {
                last_use[usize::from(a)] = i;
                last_use[usize::from(b)] = i;
            }
            Node::Load(_) | Node::Uniform(_) | Node::Ramp => {}
        }
    }
    if n > 0 {
        last_use[n - 1] = n; // root is consumed by the store after node n-1
    }

    let mut slot = [VSlot::Ramp; MAX_NODES];
    let mut in_use = 0_u16;
    let mut peak = 0_u8;
    let max_temps = match plan.mode {
        ElemMode::F64 => 5,
        ElemMode::W32 => MAX_TEMP_SLOTS,
    };

    for i in 0..n {
        match plan.nodes[i] {
            Node::Uniform(u) => {
                slot[i] = VSlot::Uniform(u);
                continue;
            }
            Node::Ramp => {
                slot[i] = VSlot::Ramp;
                continue;
            }
            Node::Un { a, .. } | Node::ShiftImm { a, .. } => {
                let ai = usize::from(a);
                if last_use[ai] == i
                    && let VSlot::Temp(t) = slot[ai]
                {
                    in_use &= !(1_u16 << t);
                }
            }
            Node::Bin { a, b, .. } => {
                for op in [a, b] {
                    let oi = usize::from(op);
                    if last_use[oi] == i
                        && let VSlot::Temp(t) = slot[oi]
                    {
                        in_use &= !(1_u16 << t);
                    }
                }
            }
            Node::Load(_) => {}
        }
        // Pick lowest free temporary slot.
        let mut chosen = None;
        for t in 0..max_temps {
            if (in_use & (1_u16 << t)) == 0 {
                chosen = Some(t as u8);
                break;
            }
        }
        let t = chosen?;
        in_use |= 1_u16 << t;
        peak = peak.max(t + 1);
        slot[i] = VSlot::Temp(t);
    }

    Some(DagSchedule {
        slot,
        peak_temps: peak,
    })
}

/// Attempts to emit the NEON map macro for `advance` (`r`).
///
/// Returns `Ok(true)` when emitted, `Ok(false)` when declined due to register pressure
/// (without mutating register allocation or emitting code), or `Err` on a real assembler
/// error.
pub(super) fn emit_map(cx: &mut Cx<'_, '_>, r: IrRef) -> Result<bool, AsmError> {
    let Some(plan) = cx.vector_plan else {
        return Ok(false);
    };
    if plan.advance != r {
        return Ok(false);
    }
    let Some(sched) = schedule_dag(&plan) else {
        cx.vector_status = Some(VectorStatus::Rejected(Reject::Pressure));
        return Ok(false);
    };

    // Collect distinct GPR inputs (excluding `dst`): limit, prev, write.first, write.view,
    // distinct read firsts/views, and W32 uniform scalars.
    let mut gpr_refs = [IrRef(0); 12];
    let mut gpr_count = 0_usize;
    let mut add_gpr = |rf: IrRef| -> usize {
        for i in 0..gpr_count {
            if gpr_refs[i] == rf {
                return i;
            }
        }
        let idx = gpr_count;
        gpr_refs[idx] = rf;
        gpr_count += 1;
        idx
    };

    let idx_limit = add_gpr(plan.limit);
    let idx_first_w = add_gpr(plan.write.first);
    let idx_view_w = add_gpr(plan.write.view);
    let mut idx_first_r = [0_usize; MAX_READS];
    let mut idx_view_r = [0_usize; MAX_READS];
    for s in 0..usize::from(plan.read_count) {
        idx_first_r[s] = add_gpr(plan.reads[s].first);
        idx_view_r[s] = add_gpr(plan.reads[s].view);
    }
    let mut idx_uni_gpr = [0_usize; MAX_UNIFORMS];
    if plan.mode == ElemMode::W32 {
        for u in 0..usize::from(plan.uniform_count) {
            idx_uni_gpr[u] = add_gpr(plan.uniforms[u]);
        }
    }
    let idx_prev = add_gpr(plan.prev);

    let need_gprs = (1 + gpr_count as u32).max(5);
    let q_per_temp = match plan.mode {
        ElemMode::F64 => 2_u32,
        ElemMode::W32 => 1_u32,
    };
    let scratch_q = u32::from(sched.peak_temps) * q_per_temp
        + u32::from(plan.uniform_count)
        + if plan.uses_ramp { 2 } else { 0 };
    let scalar_fprs = if plan.mode == ElemMode::F64 {
        u32::from(plan.uniform_count)
    } else {
        0
    };
    let need_fprs = (scratch_q + scalar_fprs).max(4);

    // Preflight register availability before any RA mutation or code emission.
    let free_gprs = GPRS.intersect(cx.free).minus(cx.excluded).minus(cx.phiset);
    let free_fprs = FPRS.intersect(cx.free).minus(cx.excluded).minus(cx.phiset);
    if free_gprs.len() < need_gprs || free_fprs.len() < need_fprs {
        cx.vector_status = Some(VectorStatus::Rejected(Reject::Pressure));
        return Ok(false);
    }
    if has_reg(cx.reg(r)) {
        let fixed_dst = cx.reg(r);
        for &inp in &gpr_refs[..gpr_count] {
            if cx.reg(inp) == fixed_dst {
                cx.vector_status = Some(VectorStatus::Rejected(Reject::Pressure));
                return Ok(false);
            }
        }
    }
    if cx.be.e.pos() < MIN_BUFFER_BYTES {
        return Err(AsmError::McodeFull);
    }

    // Allocate destination first (emits any spill store of `advance` right after `done`).
    let dst = cx.dest(r, GPRS)?;
    let mut allow_gpr = GPRS.without(dst).minus(cx.phiset);
    let mut gpr_regs = [0_u8; 12];
    for i in 0..gpr_count {
        let reg = cx.alloc1(gpr_refs[i], allow_gpr)?;
        allow_gpr = allow_gpr.without(reg);
        gpr_regs[i] = reg;
    }
    // Check pairwise distinctness of `dst` and all allocated GPRs.
    for i in 0..gpr_count {
        if gpr_regs[i] == dst {
            return Err(AsmError::BadAllocation);
        }
        for j in (i + 1)..gpr_count {
            if gpr_regs[i] == gpr_regs[j] {
                return Err(AsmError::BadAllocation);
            }
        }
    }

    // Allocate F64 uniform scalar FPRs (if any) and scratch Q registers.
    let mut allow_fpr = FPRS.minus(cx.phiset);
    let mut uni_scalar_fpr = [0_u8; MAX_UNIFORMS];
    if plan.mode == ElemMode::F64 {
        for u in 0..usize::from(plan.uniform_count) {
            let reg = cx.alloc1(plan.uniforms[u], allow_fpr)?;
            allow_fpr = allow_fpr.without(reg);
            uni_scalar_fpr[u] = reg;
        }
    }
    let mut temp_qa = [0_u8; MAX_TEMP_SLOTS];
    let mut temp_qb = [0_u8; MAX_TEMP_SLOTS];
    for t in 0..usize::from(sched.peak_temps) {
        let ra = cx.scratch(allow_fpr)?;
        allow_fpr = allow_fpr.without(ra);
        temp_qa[t] = ra;
        if plan.mode == ElemMode::F64 {
            let rb = cx.scratch(allow_fpr)?;
            allow_fpr = allow_fpr.without(rb);
            temp_qb[t] = rb;
        }
    }
    let mut uni_q = [0_u8; MAX_UNIFORMS];
    for u in 0..usize::from(plan.uniform_count) {
        let rq = cx.scratch(allow_fpr)?;
        allow_fpr = allow_fpr.without(rq);
        uni_q[u] = rq;
    }
    let (ramp_q, four_q) = if plan.uses_ramp {
        let rr = cx.scratch(allow_fpr)?;
        allow_fpr = allow_fpr.without(rr);
        let rf = cx.scratch(allow_fpr)?;
        (Some(rr), Some(rf))
    } else {
        (None, None)
    };

    let reg_a = |v: VSlot| -> Result<Fpr, AsmError> {
        Ok(fpr(match v {
            VSlot::Temp(t) => temp_qa[usize::from(t)],
            VSlot::Uniform(u) => uni_q[usize::from(u)],
            VSlot::Ramp => ramp_q.ok_or(AsmError::BadAllocation)?,
        }))
    };
    let reg_b = |v: VSlot| -> Result<Fpr, AsmError> {
        Ok(fpr(match v {
            VSlot::Temp(t) => temp_qb[usize::from(t)],
            VSlot::Uniform(u) => uni_q[usize::from(u)],
            VSlot::Ramp => return Err(AsmError::BadAllocation),
        }))
    };

    // Record `done` AFTER `dest` and all allocations, so every bypass runs any spill store.
    let done = cx.be.e.addr();
    let dst_g = gpr(dst);
    let prev_g = gpr(gpr_regs[idx_prev]);
    let limit_g = gpr(gpr_regs[idx_limit]);
    let first_w_g = gpr(gpr_regs[idx_first_w]);
    let view_w_g = gpr(gpr_regs[idx_view_w]);
    let shift = plan.mode.shift();

    // Determine whether the write store can reuse TMP from the last Load node in forward order.
    let last_load_stream = plan.nodes[..usize::from(plan.node_count)]
        .iter()
        .rev()
        .find_map(|n| match *n {
            Node::Load(s) => Some(s),
            _ => None,
        });
    let store_reuses_addr =
        last_load_stream.is_some_and(|s| plan.reads[usize::from(s)].first == plan.write.first);

    // ── Inner loop (emitted backwards from `b.hs again` up to `again:`) ───────────────
    cx.be.emit(enc::b_cond(Cond::Hs, 0))?;
    let back_branch_pos = cx.be.e.pos();

    cx.be.emit(enc::cmp_imm(Width::X, TMP, 4, false))?;
    cx.be.emit(enc::add_shifted(
        AddSub::Sub,
        Width::X,
        TMP,
        limit_g,
        dst_g,
        Shift::Lsl,
        0,
    ))?;
    cx.be
        .emit(enc::add_imm(AddSub::Add, Width::X, dst_g, dst_g, 4, false))?;

    if let (Some(rr), Some(rf)) = (ramp_q, four_q) {
        cx.be.emit(Ok(enc::vec_bin(
            VecBin::Add,
            VecElem::S,
            true,
            fpr(rr),
            fpr(rr),
            fpr(rf),
        )))?;
    }

    // Emit write store of root node.
    let root_slot = sched.slot[usize::from(plan.node_count) - 1];
    match plan.mode {
        ElemMode::F64 => {
            cx.be
                .emit(enc::ldst_q(FpMem::Str, reg_b(root_slot)?, Addr::Scaled(TMP, 16)))?;
            cx.be
                .emit(enc::ldst_q(FpMem::Str, reg_a(root_slot)?, Addr::Scaled(TMP, 0)))?;
        }
        ElemMode::W32 => {
            cx.be
                .emit(enc::ldst_q(FpMem::Str, reg_a(root_slot)?, Addr::Scaled(TMP, 0)))?;
        }
    }
    if !store_reuses_addr {
        cx.be.emit(enc::add_shifted(
            AddSub::Add,
            Width::X,
            TMP,
            first_w_g,
            dst_g,
            Shift::Lsl,
            shift,
        ))?;
    }

    // Emit DAG nodes in reverse order (from node_count-1 down to 0).
    for i in (0..usize::from(plan.node_count)).rev() {
        let dst_slot = sched.slot[i];
        match plan.nodes[i] {
            Node::Uniform(_) | Node::Ramp => {}
            Node::Load(s) => {
                let first_s_g = gpr(gpr_regs[idx_first_r[usize::from(s)]]);
                match plan.mode {
                    ElemMode::F64 => {
                        cx.be.emit(enc::ldst_q(
                            FpMem::Ldr,
                            reg_b(dst_slot)?,
                            Addr::Scaled(TMP, 16),
                        ))?;
                        cx.be.emit(enc::ldst_q(
                            FpMem::Ldr,
                            reg_a(dst_slot)?,
                            Addr::Scaled(TMP, 0),
                        ))?;
                    }
                    ElemMode::W32 => {
                        cx.be.emit(enc::ldst_q(
                            FpMem::Ldr,
                            reg_a(dst_slot)?,
                            Addr::Scaled(TMP, 0),
                        ))?;
                    }
                }
                cx.be.emit(enc::add_shifted(
                    AddSub::Add,
                    Width::X,
                    TMP,
                    first_s_g,
                    dst_g,
                    Shift::Lsl,
                    shift,
                ))?;
            }
            Node::Un { op, a } => {
                let rd = reg_a(dst_slot)?;
                let rn = reg_a(sched.slot[usize::from(a)])?;
                let (uop, elem) = match op {
                    VecUnOp::Bnot => (VecUn::Not, VecElem::B),
                    VecUnOp::Neg => (VecUn::Neg, VecElem::S),
                };
                cx.be.emit(Ok(enc::vec_un(uop, elem, true, rd, rn)))?;
            }
            Node::ShiftImm { op, a, amount } => {
                let rd = reg_a(dst_slot)?;
                let rn = reg_a(sched.slot[usize::from(a)])?;
                let sop = match op {
                    VecShiftOp::Shl => VecShiftImm::Shl,
                    VecShiftOp::Sshr => VecShiftImm::Sshr,
                    VecShiftOp::Ushr => VecShiftImm::Ushr,
                };
                cx.be.emit(enc::vec_shift_imm(
                    sop,
                    VecElem::S,
                    true,
                    rd,
                    rn,
                    u32::from(amount),
                ))?;
            }
            Node::Bin { op, a, b } => {
                let sa = sched.slot[usize::from(a)];
                let sb = sched.slot[usize::from(b)];
                match plan.mode {
                    ElemMode::F64 => {
                        let vop = match op {
                            VecBinOp::Fadd => VecBin::Fadd,
                            VecBinOp::Fsub => VecBin::Fsub,
                            VecBinOp::Fmul => VecBin::Fmul,
                            _ => return Err(AsmError::BadIr("non-f64 op in f64 map")),
                        };
                        cx.be.emit(Ok(enc::vec_bin(
                            vop,
                            VecElem::D,
                            true,
                            reg_b(dst_slot)?,
                            reg_b(sa)?,
                            reg_b(sb)?,
                        )))?;
                        cx.be.emit(Ok(enc::vec_bin(
                            vop,
                            VecElem::D,
                            true,
                            reg_a(dst_slot)?,
                            reg_a(sa)?,
                            reg_a(sb)?,
                        )))?;
                    }
                    ElemMode::W32 => {
                        let (vop, elem) = match op {
                            VecBinOp::Add => (VecBin::Add, VecElem::S),
                            VecBinOp::Sub => (VecBin::Sub, VecElem::S),
                            VecBinOp::Mul => (VecBin::Mul, VecElem::S),
                            VecBinOp::Band => (VecBin::And, VecElem::B),
                            VecBinOp::Bor => (VecBin::Orr, VecElem::B),
                            VecBinOp::Bxor => (VecBin::Eor, VecElem::B),
                            _ => return Err(AsmError::BadIr("non-w32 op in w32 map")),
                        };
                        cx.be.emit(Ok(enc::vec_bin(
                            vop,
                            elem,
                            true,
                            reg_a(dst_slot)?,
                            reg_a(sa)?,
                            reg_a(sb)?,
                        )))?;
                    }
                }
            }
        }
    }

    // Per-chunk poll check at top of `again:`.
    cx.be.e.cbz(true, Width::W, TMP, done).map_err(asm_error)?;
    cx.be
        .emit(enc::ldst(IntMem::Ldrh, TMP, Addr::Scaled(TH, TH_POLL)))?;

    // Patch `b.hs again`.
    let again_pos = cx.be.e.pos();
    let back_word = cx.be.word_at(back_branch_pos);
    let back_offset = again_pos as i64 - back_branch_pos as i64;
    let patched =
        enc::with_branch_offset(back_word, back_offset).map_err(|_| AsmError::BranchRange)?;
    cx.be.patch(back_branch_pos, patched);

    // ── One-time ramp initialization (W32 mode, emitted backwards) ────────────────────
    if let (Some(rr), Some(rf)) = (ramp_q, four_q) {
        let rr = fpr(rr);
        let rf = fpr(rf);
        // vFour.4s = [4, 4, 4, 4]
        cx.be.emit(enc::dup_gpr(VecElem::S, rf, TMP))?;
        cx.be
            .emit(enc::move_wide(MoveWide::Movz, Width::W, TMP, 4, 0))?;
        // vRamp.4s = [j, j+1, j+2, j+3]
        for lane in (1..=3_u32).rev() {
            cx.be.emit(enc::ins_gpr(VecElem::S, rr, lane, TMP))?;
            cx.be
                .emit(enc::add_imm(AddSub::Add, Width::W, TMP, dst_g, lane, false))?;
        }
        cx.be.emit(enc::dup_gpr(VecElem::S, rr, dst_g))?;
    }

    // ── One-time uniform broadcasts (emitted backwards) ───────────────────────────────
    for u in (0..usize::from(plan.uniform_count)).rev() {
        let qk = fpr(uni_q[u]);
        match plan.mode {
            ElemMode::F64 => {
                cx.be
                    .emit(Ok(enc::dup_low_2d(qk, fpr(uni_scalar_fpr[u]))))?;
            }
            ElemMode::W32 => {
                cx.be
                    .emit(enc::dup_gpr(VecElem::S, qk, gpr(gpr_regs[idx_uni_gpr[u]])))?;
            }
        }
    }

    // ── Runtime disjoint-or-identical byte-span checks (emitted backwards) ────────────
    if plan.span_check_count() > 0 {
        for s in (0..usize::from(plan.read_count)).rev() {
            if plan.read_alias[s] != Alias::NeedsSpanCheck {
                continue;
            }
            let first_r_g = gpr(gpr_regs[idx_first_r[s]]);
            let skip = cx.be.e.addr();
            // if 0 < |first_r - first_w| <u ((n - j) << shift): goto done
            cx.be.e.b_cond(Cond::Lo, done).map_err(asm_error)?;
            cx.be
                .emit(enc::cmp(Width::X, TMP, TMP2, Shift::Lsl, shift))?;
            cx.be.emit(enc::cond_select(
                CondSel::Csneg,
                Width::X,
                TMP,
                TMP,
                TMP,
                Cond::Hs,
            ))?;
            cx.be.e.cbz(false, Width::X, TMP, skip).map_err(asm_error)?;
            cx.be.emit(enc::add_shifted(
                AddSub::Subs,
                Width::X,
                TMP,
                first_r_g,
                first_w_g,
                Shift::Lsl,
                0,
            ))?;
        }
        // TMP2 = n - j (used by cmp TMP, TMP2, lsl #shift above)
        cx.be.emit(enc::add_shifted(
            AddSub::Sub,
            Width::X,
            TMP2,
            limit_g,
            dst_g,
            Shift::Lsl,
            0,
        ))?;
    }

    // ── Per-view private backing and bounds checks (emitted backwards) ────────────────
    let mut views_to_check: [Reg; 3] = [0; 3];
    let mut nviews = 0_usize;
    views_to_check[nviews] = gpr_regs[idx_view_w];
    nviews += 1;
    for s in 0..usize::from(plan.read_count) {
        let vr = gpr_regs[idx_view_r[s]];
        if !views_to_check[..nviews].contains(&vr) {
            views_to_check[nviews] = vr;
            nviews += 1;
        }
    }
    let _ = view_w_g;
    for &vr in views_to_check[..nviews].iter().rev() {
        emit_view_check(cx, gpr(vr), limit_g, done)?;
    }

    // ── Range & threshold checks (emitted backwards) ──────────────────────────────────
    // if n - j < threshold: goto done
    cx.be.e.b_cond(Cond::Lo, done).map_err(asm_error)?;
    cx.be
        .emit(enc::cmp_imm(Width::X, TMP, plan.threshold, false))?;
    cx.be.emit(enc::add_shifted(
        AddSub::Sub,
        Width::X,
        TMP,
        limit_g,
        dst_g,
        Shift::Lsl,
        0,
    ))?;

    // if (n >>logical 31) != 0: goto done
    cx.be.e.b_cond(Cond::Ne, done).map_err(asm_error)?;
    cx.be
        .emit(enc::tst_imm(Width::X, limit_g, !0x7fff_ffff_u64))?;

    // if j >=u n: goto done
    cx.be.e.b_cond(Cond::Hs, done).map_err(asm_error)?;
    cx.be
        .emit(enc::cmp(Width::X, dst_g, limit_g, Shift::Lsl, 0))?;

    // if j == 0: goto done
    cx.be.e.cbz(false, Width::X, dst_g, done).map_err(asm_error)?;

    // ── Original exact 64-bit scalar add: j = prev + delta ────────────────────────────
    cx.be.emit(enc::add_imm(
        AddSub::Add,
        Width::X,
        dst_g,
        prev_g,
        u32::from(plan.delta),
        false,
    ))?;

    cx.vector_status = Some(VectorStatus::Emitted {
        mode: plan.mode,
        scalar_strip: plan.scalar_strip,
        op_count: plan.alu_ops,
        threshold: plan.threshold,
    });
    Ok(true)
}

/// Emits the 15-instruction private-backing & bounds check for one typed-array view (backwards).
fn emit_view_check(
    cx: &mut Cx<'_, '_>,
    view_g: Gpr,
    limit_g: Gpr,
    done: u64,
) -> Result<(), AsmError> {
    // if v.JsTaByteEnd >u cell.BackingByteLen: goto done
    cx.be.e.b_cond(Cond::Hi, done).map_err(asm_error)?;
    cx.be
        .emit(enc::cmp(Width::X, TMP, TMP2, Shift::Lsl, 0))?;
    cx.be.emit(enc::ldst(
        IntMem::LdrX,
        TMP2,
        Addr::Scaled(TMP2, Field::BackingByteLen.offset() as i64),
    ))?;
    cx.be.emit(enc::ldst(
        IntMem::LdrX,
        TMP,
        Addr::Scaled(view_g, Field::JsTaByteEnd.offset() as i64),
    ))?;

    // if u64(cell.exports) != 0: goto done
    cx.be.e.cbz(true, Width::X, TMP, done).map_err(asm_error)?;
    cx.be.emit(enc::ldst(
        IntMem::LdrX,
        TMP,
        Addr::Scaled(TMP2, BackingCell::EXPORT_COUNT_OFFSET as i64),
    ))?;

    // if u8(cell.state) != PRIVATE_STATE: goto done
    cx.be.e.b_cond(Cond::Ne, done).map_err(asm_error)?;
    cx.be.emit(enc::cmp_imm(
        Width::W,
        TMP,
        u32::from(BackingCell::PRIVATE_STATE),
        false,
    ))?;
    cx.be.emit(enc::ldst(
        IntMem::Ldrb,
        TMP,
        Addr::Scaled(TMP2, BackingCell::STATE_OFFSET as i64),
    ))?;

    // cell = v.JsTaCell
    cx.be.emit(enc::ldst(
        IntMem::LdrX,
        TMP2,
        Addr::Scaled(view_g, Field::JsTaCell.offset() as i64),
    ))?;

    // if n >u v.JsTaLength: goto done
    cx.be.e.b_cond(Cond::Hi, done).map_err(asm_error)?;
    cx.be
        .emit(enc::cmp(Width::X, limit_g, TMP, Shift::Lsl, 0))?;
    cx.be.emit(enc::ldst(
        IntMem::LdrX,
        TMP,
        Addr::Scaled(view_g, Field::JsTaLength.offset() as i64),
    ))?;

    // if u8(v.JsTaFlags) != 0: goto done
    cx.be.e.cbz(true, Width::W, TMP, done).map_err(asm_error)?;
    cx.be.emit(enc::ldst(
        IntMem::Ldrb,
        TMP,
        Addr::Scaled(view_g, Field::JsTaFlags.offset() as i64),
    ))
}

#[cfg(test)]
mod tests {
    use isa::arm64::decode;

    use crate::asm::arm64::Arm64;
    use crate::asm::{Input, VectorStatus, assemble};
    use crate::ir::parse::parse;
    use crate::ir::{IrOp, IrRef};
    use crate::opt::vector::ElemMode;

    #[test]
    fn done_label_sits_before_advance_spill_store_and_all_bypasses_target_it() {
        let text = "\
trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x21
0003 > int SLOAD #1 #0x21
0004 i64 CONV 0003 int.i64
0005 > int SLOAD #2 #0x21
0006 + i64 CONV 0005 int.i64
0007 > flt SLOAD #3 #0x21
0008 ptr FLOAD 0002 jsta.cell
0009 i64 FLOAD 0002 jsta.byte_offset
0010 ptr FLOAD 0008 backing.data
0011 ptr ADD 0010 0009
snap 1 ins 0012 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]
0012 > nil LOOP
0013 ptr AREF 0011 0006
0014 flt XLOAD 0013 #0x3
0015 flt ADD 0014 0007
0016 nil XSTORE 0013 0015
0017 + i64 ADD 0006 K004
snap 2 ins 0018 pc 16 top 4 depth 0 flags 16 count 0 mcofs 0 [ 2:0017 ]
0018 > nil LT 0017 0004
snap 3 ins 0019 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0017 ]
0019 > nil POLL
0020 i64 PHI 0006 0017
";
        let mut ir = parse(text).expect("parses");
        let mut buf = vec![0_u8; 1 << 14];
        let origin = buf.as_ptr() as u64;
        let be = Arm64::new(&mut buf, origin, 1, origin, isa::arm64::CpuFeatures::BASELINE);
        let input = Input {
            calls: &[],
            code_addr: 0x1000,
            parent: None,
            link: None,
            rebase: false,
            job_end: false,
            uprec: None,
            downrec: None,
            alloc: None,
            room_check: None,
            marks: true,
            samples: 0,
            vector_header: Some(4),
        };
        let (assembled, _) = assemble(&mut ir, be, input).expect("assembles");
        let marks = assembled.marks.expect("marks");
        let (adv_ref, status) = marks.vector.expect("vector status");
        assert!(matches!(
            status,
            VectorStatus::Emitted {
                mode: ElemMode::F64,
                scalar_strip: 1,
                op_count: 1,
                ..
            }
        ));
        assert_eq!(ir.op(adv_ref), IrOp::ADD);

        let idx = marks
            .ins
            .iter()
            .position(|&(r, _)| r == adv_ref)
            .expect("advance mark");
        let adv_start = marks.ins[idx].1;
        let adv_end = if idx == 0 {
            marks.tail
        } else {
            marks.ins[idx - 1].1
        };
        let mut forward_targets = Vec::new();
        let mut back_branches = 0_usize;
        let mut saw_ldr_q = false;
        let mut saw_str_q = false;
        let mut saw_fadd_2d = false;

        let mut pos = adv_start;
        while pos < adv_end {
            let word = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
            let decoded = decode(word, origin + pos as u64);
            assert!(
                !decoded.text.contains(".word"),
                "undecoded word at {pos}: {}",
                decoded.text
            );
            if decoded.text.starts_with("ldr q") {
                saw_ldr_q = true;
            } else if decoded.text.starts_with("str q") {
                saw_str_q = true;
            } else if decoded.text.starts_with("fadd ") && decoded.text.contains(".2d") {
                saw_fadd_2d = true;
            }
            if let Some(target_addr) = decoded.target {
                let target_pos = (target_addr - origin) as usize;
                if target_pos > pos {
                    forward_targets.push(target_pos);
                } else {
                    back_branches += 1;
                    assert!(target_pos > adv_start && target_pos < pos);
                }
            }
            pos += 4;
        }
        assert!(saw_ldr_q && saw_str_q && saw_fadd_2d);
        assert_eq!(back_branches, 1, "exactly one internal vector backedge");
        assert!(!forward_targets.is_empty());
        for t in forward_targets {
            assert_eq!(t, adv_end, "bypass target {t:#x} != done {adv_end:#x}");
        }
        let _ = IrRef(0);
    }
}
