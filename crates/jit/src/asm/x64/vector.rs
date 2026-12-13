//! Closed SSE packets: only scalar inputs and outputs cross the boundary. Like
//! the rest of the trace, all blocks and instructions are emitted backwards.

use isa::x64::{Alu, Cond, Emitter, Gpr, Mem, RegMem, Scale, Shift, Sse41, Width, Xmm, forms};
use vm::js_runtime::buffers::BackingCell;

use super::{Cx, FPRS, FTMP, GPRS, POLL_MASK, TH, TH_POLL, TMP, asm_error, gpr, xmm};
use crate::asm::{AsmError, Reg, RegSet, has_reg};
use crate::ir::{Field, IrRef};
use crate::opt::vector::schedule::{MAX_TEMP_SLOTS, VSlot, schedule_dag};
use crate::opt::vector::{
    Alias, ElemMode, MAX_UNIFORMS, MapPlan, Node, Reject, VecBinOp, VecShiftOp, VecUnOp,
    VectorPlan, VectorStatus,
};

mod slp;

pub(super) fn emit(cx: &mut Cx<'_, '_>, r: IrRef) -> Result<bool, AsmError> {
    let packet = match &cx.vector_plan {
        Some(VectorPlan::Map(p)) if p.advance == r => None,
        Some(VectorPlan::Slp(p)) => match p.packet_at(r) {
            Some(i) => Some(i),
            None => return Ok(false),
        },
        _ => return Ok(false),
    };
    let mut plan = cx.vector_plan.take().unwrap();
    let emitted = match &mut plan {
        VectorPlan::Map(p) => emit_map(cx, p)?,
        VectorPlan::Slp(p) => {
            let pkt = &mut p.packets[packet.unwrap()];
            pkt.emitted = slp::emit_packet(cx, pkt)?;
            pkt.declined = !pkt.emitted;
            pkt.emitted
        }
    };
    cx.vector_plan = Some(plan);
    if !emitted && cx.vector_status.is_none() {
        cx.vector_status = Some(VectorStatus::Rejected(Reject::Pressure));
    }
    Ok(emitted)
}

/// One entry per distinct GPR input. Protect all already assigned inputs
/// before the first allocation, including ones whose last use is here.
#[derive(Default)]
struct Inputs {
    refs: [(IrRef, Reg); 12],
    len: usize,
    held: RegSet,
}

impl Inputs {
    fn add(&mut self, cx: &Cx<'_, '_>, r: IrRef) {
        if let Some(slot) = self.refs.get_mut(self.len) {
            let reg = cx.reg(r);
            *slot = (r, reg);
            if has_reg(reg) {
                self.held = self.held.with(reg);
            }
        }
        self.len += 1;
    }

    fn allocate(&mut self, cx: &mut Cx<'_, '_>, mut allow: RegSet) -> Result<RegSet, AsmError> {
        allow = allow.minus(self.held);
        for (r, reg) in &mut self.refs[..self.len] {
            *reg = cx.alloc1(*r, allow)?;
            allow = allow.without(*reg);
        }
        Ok(allow)
    }

    fn get(&self, r: IrRef) -> Gpr {
        let (_, reg) = self.refs[..self.len].iter().find(|(k, _)| *k == r).unwrap();
        gpr(*reg)
    }
}

fn scratch(cx: &mut Cx<'_, '_>, free: &mut RegSet) -> Result<Xmm, AsmError> {
    let reg = cx.scratch(*free)?;
    *free = free.without(reg);
    Ok(xmm(reg))
}

fn copy(e: &mut Emitter<'_>, dst: Xmm, src: Xmm) {
    if dst != src {
        e.movaps_rr(dst, src);
    }
}

/// Two-address arithmetic. For a dying RHS of a noncommutative operation
/// (including *all* FP operations), preserve its bits in the reserved XMM.
fn binary(e: &mut Emitter<'_>, cap: Option<Sse41>, op: VecBinOp, dst: Xmm, mut a: Xmm, mut b: Xmm) {
    let save_rhs = dst == b && dst != a && !op.can_swap();
    if dst == b && op.can_swap() {
        core::mem::swap(&mut a, &mut b);
    }
    let src = RegMem::Reg(if save_rhs { FTMP } else { b });
    match op {
        VecBinOp::Fadd => forms::addpd_xmm_xmmm128(e, dst, src),
        VecBinOp::Fsub => forms::subpd_xmm_xmmm128(e, dst, src),
        VecBinOp::Fmul => forms::mulpd_xmm_xmmm128(e, dst, src),
        VecBinOp::Add => forms::paddd_xmm_xmmm128(e, dst, src),
        VecBinOp::Sub => forms::psubd_xmm_xmmm128(e, dst, src),
        VecBinOp::Mul => forms::pmulld_xmm_xmmm128(e, cap.expect("priced SSE4.1 multiply"), dst, src),
        VecBinOp::Band => forms::pand_xmm_xmmm128(e, dst, src),
        VecBinOp::Bor => forms::por_xmm_xmmm128(e, dst, src),
        VecBinOp::Bxor => forms::pxor_xmm_xmmm128(e, dst, src),
    }
    copy(e, dst, a);
    if save_rhs {
        e.movaps_rr(FTMP, b);
    }
}

fn unary(e: &mut Emitter<'_>, op: VecUnOp, dst: Xmm, src: Xmm) {
    let tmp = if dst == src { FTMP } else { dst };
    match op {
        VecUnOp::Bnot => {
            forms::pxor_xmm_xmmm128(e, dst, RegMem::Reg(if dst == src { tmp } else { src }));
            forms::pcmpeqd_xmm_xmmm128(e, tmp, RegMem::Reg(tmp));
        }
        VecUnOp::Neg => {
            copy(e, dst, tmp);
            forms::psubd_xmm_xmmm128(e, tmp, RegMem::Reg(src));
            forms::pxor_xmm_xmmm128(e, tmp, RegMem::Reg(tmp));
        }
    }
}

fn shift(e: &mut Emitter<'_>, op: VecShiftOp, dst: Xmm, src: Xmm, amount: u8) {
    match op {
        VecShiftOp::Shl => forms::pslld_xmm_imm8(e, dst, amount),
        VecShiftOp::Sshr => forms::psrad_xmm_imm8(e, dst, amount),
        VecShiftOp::Ushr => forms::psrld_xmm_imm8(e, dst, amount),
    }
    copy(e, dst, src);
}

fn splat(e: &mut Emitter<'_>, dst: Xmm, src: Gpr) {
    e.pshufd_rr(dst, dst, 0);
    e.movd_xr(dst, src);
}

fn private(e: &mut Emitter<'_>, view: Gpr, fail: u64) -> Result<(), AsmError> {
    e.jcc(Cond::B, fail).map_err(asm_error)?;
    e.alu_rm(Alu::Cmp, Width::W64, TMP, Mem::base(view, Field::JsTaByteEnd.offset() as i32));
    e.mov_rm(Width::W64, TMP, Mem::base(TMP, Field::BackingByteLen.offset() as i32));
    e.jcc(Cond::Ne, fail).map_err(asm_error)?;
    e.alu_mi(Alu::Cmp, Width::W64, Mem::base(TMP, BackingCell::EXPORT_COUNT_OFFSET as i32), 0);
    e.jcc(Cond::Ne, fail).map_err(asm_error)?;
    e.alu_mi8(Alu::Cmp, Mem::base(TMP, BackingCell::STATE_OFFSET as i32), BackingCell::PRIVATE_STATE);
    e.mov_rm(Width::W64, TMP, Mem::base(view, Field::JsTaCell.offset() as i32));
    e.jcc(Cond::Ne, fail).map_err(asm_error)?;
    e.alu_mi8(Alu::Cmp, Mem::base(view, Field::JsTaFlags.offset() as i32), 0);
    Ok(())
}

fn emit_map(cx: &mut Cx<'_, '_>, p: &MapPlan) -> Result<bool, AsmError> {
    let Some(sched) = schedule_dag(p) else { return Ok(false) };
    let fp = p.mode == ElemMode::F64;
    let parts = if fp { 2 } else { 1 };
    let mut inputs = Inputs::default();
    inputs.add(cx, p.prev);
    p.extra_uses(p.advance, |r| {
        if !fp || !cx.ir.ty(r).is_fp() {
            inputs.add(cx, r);
        }
    });
    let uniforms = &p.uniforms[..usize::from(p.uniform_count)];
    let new_scalars = if fp { uniforms.iter().filter(|&&r| !has_reg(cx.reg(r))).count() } else { 0 };
    let nx = parts * usize::from(sched.peak_temps) + uniforms.len() + new_scalars
        + if p.uses_ramp { 2 } else { 0 };
    let spans = p.span_check_count() != 0;
    let ng = inputs.len - inputs.held.len() as usize + usize::from(spans)
        + usize::from(!has_reg(cx.reg(p.advance)));
    let free = cx.free.minus(cx.excluded).minus(cx.phiset);
    if free.intersect(GPRS).len() < ng as u32 || free.intersect(FPRS).len() < nx as u32 {
        return Ok(false);
    }

    // dest emits the spill store in the continuation. No branch, including a
    // failed admission test or poll, may skip that store of the current j.
    let dst = cx.dest(p.advance, free.intersect(GPRS))?;
    let allow = inputs.allocate(cx, free.intersect(GPRS).without(dst))?;
    let span = if spans { Some(gpr(cx.scratch(allow)?)) } else { None };
    let mut scalar = [FTMP; MAX_UNIFORMS];
    let mut free_x = free.intersect(FPRS);
    if fp {
        for (i, &r) in uniforms.iter().enumerate() {
            let reg = cx.alloc1(r, free_x)?;
            scalar[i] = xmm(reg);
            free_x = free_x.without(reg);
        }
    }
    let mut broadcast = [FTMP; MAX_UNIFORMS];
    for x in &mut broadcast[..uniforms.len()] {
        *x = scratch(cx, &mut free_x)?;
    }
    let mut temps = [[FTMP; MAX_TEMP_SLOTS]; 2];
    for part in &mut temps[..parts] {
        for x in &mut part[..usize::from(sched.peak_temps)] {
            *x = scratch(cx, &mut free_x)?;
        }
    }
    let ramp = if p.uses_ramp {
        Some((scratch(cx, &mut free_x)?, scratch(cx, &mut free_x)?))
    } else {
        None
    };
    let j = gpr(dst);
    let limit = inputs.get(p.limit);
    let first = inputs.get(p.write.first);
    let scale = if fp { Scale::S8 } else { Scale::S4 };
    let addr = |base, part: usize| Mem::indexed(base, j, scale, (part * 16) as i32).unwrap();
    let reg = |i: usize, part: usize| match sched.slot[i] {
        VSlot::Temp(t) => temps[part][usize::from(t)],
        VSlot::Uniform(u) => broadcast[usize::from(u)],
        VSlot::Ramp => ramp.unwrap().0,
    };
    let cap = cx.be.sse41;
    let e = &mut cx.be.e;
    let done = e.addr();
    let back = e.jcc32_fixup(Cond::Ae);
    e.alu_ri(Alu::Cmp, Width::W64, TMP, 4);
    e.alu_rr(Alu::Sub, Width::W64, TMP, j);
    e.mov_rr(Width::W64, TMP, limit);
    e.alu_ri(Alu::Add, Width::W64, j, 4);
    if let Some((indices, four)) = ramp {
        forms::paddd_xmm_xmmm128(e, indices, RegMem::Reg(four));
    }
    let nodes = &p.nodes[..usize::from(p.node_count)];
    for part in (0..parts).rev() {
        let src = reg(nodes.len() - 1, part);
        let mem = RegMem::Mem(addr(first, part));
        if fp {
            forms::movupd_xmmm128_xmm(e, mem, src);
        } else {
            forms::movdqu_xmmm128_xmm(e, mem, src);
        }
    }
    for (i, node) in nodes.iter().enumerate().rev() {
        for part in 0..parts {
            let dst = reg(i, part);
            let arg = |a: u8| reg(usize::from(a), part);
            match *node {
                Node::Load(s) => {
                    let base = inputs.get(p.reads[usize::from(s)].first);
                    let mem = RegMem::Mem(addr(base, part));
                    if fp {
                        forms::movupd_xmm_xmmm128(e, dst, mem);
                    } else {
                        forms::movdqu_xmm_xmmm128(e, dst, mem);
                    }
                }
                Node::Bin { op, a, b } => binary(e, cap, op, dst, arg(a), arg(b)),
                Node::Un { op, a } => unary(e, op, dst, arg(a)),
                Node::ShiftImm { op, a, amount } => shift(e, op, dst, arg(a), amount),
                Node::Uniform(_) | Node::Ramp => {}
            }
        }
    }
    e.jcc(Cond::Ne, done).map_err(asm_error)?;
    e.test_mi(Width::W32, Mem::base(TH, TH_POLL), POLL_MASK);
    e.fix(back, e.addr()).map_err(asm_error)?;

    if let Some((indices, four)) = ramp {
        splat(e, four, TMP);
        e.mov_ri32(TMP, 4);
        forms::paddd_xmm_xmmm128(e, indices, RegMem::Reg(four));
        splat(e, four, j);
        forms::punpcklqdq_xmm_xmmm128(e, indices, RegMem::Reg(four));
        e.movq_xr(four, TMP);
        e.mov_ri64(TMP, (3 << 32) | 2);
        e.movq_xr(indices, TMP);
        e.mov_ri64(TMP, 1 << 32);
    }
    for (i, &r) in uniforms.iter().enumerate() {
        if fp {
            e.pshufd_rr(broadcast[i], scalar[i], 0x44);
        } else {
            splat(e, broadcast[i], inputs.get(r));
        }
    }
    let reads = &p.reads[..usize::from(p.read_count)];
    if let Some(bytes) = span {
        for (i, read) in reads.iter().enumerate() {
            if p.read_alias[i] != Alias::NeedsSpanCheck { continue; }
            // Identical mappings are safe. Otherwise require |read-write| >= bytes.
            let next = e.addr();
            e.jcc(Cond::B, done).map_err(asm_error)?;
            e.alu_rr(Alu::Cmp, Width::W64, TMP, bytes);
            let compare = e.addr();
            e.neg_r(Width::W64, TMP);
            e.jcc(Cond::Ae, compare).map_err(asm_error)?;
            e.jcc(Cond::E, next).map_err(asm_error)?;
            e.alu_rr(Alu::Sub, Width::W64, TMP, first);
            e.mov_rr(Width::W64, TMP, inputs.get(read.first));
        }
        e.shift_ri(Shift::Shl, Width::W64, bytes, p.mode.shift() as u8);
        e.alu_rr(Alu::Sub, Width::W64, bytes, j);
        e.mov_rr(Width::W64, bytes, limit);
    }
    for (i, view) in core::iter::once(p.write.view).chain(reads.iter().map(|r| r.view)).enumerate() {
        if i > 0 && (view == p.write.view || (i == 2 && view == reads[0].view)) { continue; }
        let v = inputs.get(view);
        private(e, v, done)?;
        e.jcc(Cond::A, done).map_err(asm_error)?;
        e.alu_rm(Alu::Cmp, Width::W64, limit, Mem::base(v, Field::JsTaLength.offset() as i32));
    }
    e.jcc(Cond::B, done).map_err(asm_error)?;
    e.alu_ri(Alu::Cmp, Width::W64, TMP, p.threshold as i32);
    e.alu_rr(Alu::Sub, Width::W64, TMP, j);
    e.mov_rr(Width::W64, TMP, limit);
    e.jcc(Cond::A, done).map_err(asm_error)?;
    e.alu_ri(Alu::Cmp, Width::W64, limit, i32::MAX);
    e.jcc(Cond::Ae, done).map_err(asm_error)?;
    e.alu_rr(Alu::Cmp, Width::W64, j, limit);
    e.jcc(Cond::E, done).map_err(asm_error)?;
    e.test_rr(Width::W64, j, j);
    e.lea(Width::W64, j, Mem::base(inputs.get(p.prev), i32::from(p.delta)));
    cx.vector_status = Some(VectorStatus::Emitted {
        mode: p.mode, scalar_strip: p.scalar_strip, op_count: p.alu_ops, threshold: p.threshold,
    });
    Ok(true)
}
