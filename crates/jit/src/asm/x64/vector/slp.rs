//! Four independent word DAGs. A failed memory check keeps scalar load/store
//! widths and the recorded lane order, with the same register-only arithmetic.

use super::*;
use crate::opt::vector::schedule::{MAX_SLP_SLOTS, schedule_slp_dag};
use crate::opt::vector::slp::{MAX_SLP_NODES, MAX_SLP_OUTPUTS, ScalarExt, SlpNode, SlpOutput, SlpPacket};

struct Packet<'a> {
    plan: &'a SlpPacket,
    ir: &'a crate::ir::IrBuf,
    inputs: Inputs,
    outputs: [[Option<Gpr>; 4]; MAX_SLP_OUTPUTS],
    regs: [Xmm; MAX_SLP_NODES],
    cap: Option<Sse41>,
}

pub(super) fn emit_packet(cx: &mut Cx<'_, '_>, p: &SlpPacket) -> Result<bool, AsmError> {
    let Some(sched) = schedule_slp_dag(p) else { return Ok(false) };
    let mut inputs = Inputs::default();
    // Constants that are only splatted need not occupy a GPR across the
    // packet (notably the two carry masks in a three-output word DAG),
    // but constant views/bases (e.g. module-level `KGC` typed arrays) and
    // packed constants still need GPRs.
    let nodes = &p.nodes[..usize::from(p.node_count)];
    let outs = &p.outputs[..usize::from(p.output_count)];
    p.extra_uses(p.anchor, |r| {
        let needs_gpr = !r.is_const()
            || nodes.iter().any(|n| match *n {
                SlpNode::Pack(lanes) => lanes.contains(&r),
                SlpNode::LoadContig { view, first, ptr0, .. } => {
                    view == r || first == r || ptr0 == r
                }
                _ => false,
            })
            || outs.iter().any(|o| match *o {
                SlpOutput::Store { view, first, ptr0, .. } => {
                    view == r || first == r || ptr0 == r
                }
                SlpOutput::Scalar { .. } => false,
            });
        if needs_gpr {
            inputs.add(cx, r);
        }
    });
    let mut free_x = FPRS.intersect(cx.free).minus(cx.excluded).minus(cx.phiset);
    let allow = GPRS.minus(cx.excluded).minus(cx.phiset);
    let mut new_dsts = 0;
    for &out in outs {
        if let SlpOutput::Scalar { refs, .. } = out {
            for r in refs {
                if cx.used(r) && !has_reg(cx.reg(r)) { new_dsts += 1; }
            }
        }
    }
    // Inputs and outputs need not coexist: all stores and packs precede
    // extracts. Scalar RA may restore unrelated GPRs *after* the packet;
    // never evict a PHI or allocate a spill home for a 128-bit value.
    let needed = inputs.len + usize::from(p.has_memory());
    if inputs.len > inputs.refs.len()
        || needed > allow.union(inputs.held).len() as usize
        || new_dsts > allow.intersect(cx.free).len()
        || free_x.len() < u32::from(sched.peak_q)
    {
        return Ok(false);
    }
    let mut outputs = [[None; 4]; MAX_SLP_OUTPUTS];
    let mut free_dst = allow.intersect(cx.free);
    for (i, &out) in outs.iter().enumerate() {
        if let SlpOutput::Scalar { refs, .. } = out {
            for (lane, r) in refs.into_iter().enumerate() {
                if cx.used(r) {
                    let reg = cx.dest(r, free_dst)?;
                    free_dst = free_dst.without(reg);
                    outputs[i][lane] = Some(gpr(reg));
                }
            }
        }
    }
    let rest = inputs.allocate(cx, allow)?;
    let mut slots = [FTMP; MAX_SLP_SLOTS];
    for x in &mut slots[..usize::from(sched.peak_q)] {
        *x = scratch(cx, &mut free_x)?;
    }
    let max = if p.has_memory() { Some(gpr(cx.scratch(rest)?)) } else { None };
    let packet = Packet {
        plan: p, ir: cx.ir, inputs, outputs, regs: sched.slot.map(|i| slots[usize::from(i)]), cap: cx.be.sse41,
    };
    if let Some(max) = max {
        let e = &mut cx.be.e;
        let done = e.addr();
        packet.body(e, true);
        let fallback = e.addr();
        e.jmp(done).map_err(asm_error)?;
        packet.body(e, false);
        packet.checks(e, max, fallback)?;
    } else {
        packet.body(&mut cx.be.e, false);
    }
    let (packets, outputs, ops) = match cx.vector_status {
        Some(VectorStatus::SlpEmitted { packets, outputs, ops }) => (packets, outputs, ops),
        _ => (0, 0, 0),
    };
    cx.vector_status = Some(VectorStatus::SlpEmitted {
        packets: packets + 1, outputs: outputs + p.output_count, ops: ops.saturating_add(p.alu_ops),
    });
    Ok(true)
}

impl Packet<'_> {
    fn pack(&self, e: &mut Emitter<'_>, dst: Xmm, lanes: impl Fn(u8) -> RegMem<Gpr>) {
        if let Some(cap) = self.cap {
            for i in (1..4).rev() {
                forms::pinsrd_xmm_rm32_imm8(e, cap, dst, lanes(i), i);
            }
            forms::movd_xmm_rm32(e, dst, lanes(0));
        } else {
            for i in (1..4).rev() {
                forms::por_xmm_xmmm128(e, dst, RegMem::Reg(FTMP));
                forms::pslldq_xmm_imm8(e, FTMP, i * 4);
                forms::movd_xmm_rm32(e, FTMP, lanes(i));
            }
            forms::movd_xmm_rm32(e, dst, lanes(0));
        }
    }

    fn extract(&self, e: &mut Emitter<'_>, dst: RegMem<Gpr>, src: Xmm, lane: u8) {
        if lane == 0 {
            forms::movd_rm32_xmm(e, dst, src);
        } else if let Some(cap) = self.cap {
            forms::pextrd_rm32_xmm_imm8(e, cap, dst, src, lane);
        } else {
            forms::movd_rm32_xmm(e, dst, FTMP);
            e.pshufd_rr(FTMP, src, lane);
        }
    }

    fn body(&self, e: &mut Emitter<'_>, scalar: bool) {
        let outs = &self.plan.outputs[..usize::from(self.plan.output_count)];
        let reg = |i: u8| self.regs[usize::from(i)];
        let mem = |p, lane: u8| Mem::base(self.inputs.get(p), i32::from(lane) * 4);
        for (i, &out) in outs.iter().enumerate().rev() {
            if let SlpOutput::Scalar { root, ext, .. } = out {
                for (lane, dst) in self.outputs[i].iter().enumerate().rev() {
                    if let Some(dst) = *dst {
                        if ext[lane] == ScalarExt::Signed { e.movsxd_rr(dst, dst); }
                        self.extract(e, RegMem::Reg(dst), reg(root), lane as u8);
                    }
                }
            }
        }
        if scalar {
            for &(oi, lane) in self.plan.store_schedule[..usize::from(self.plan.store_schedule_len)]
                .iter()
                .rev()
            {
                if let SlpOutput::Store { root, ptr0, .. } = outs[usize::from(oi)] {
                    self.extract(e, RegMem::Mem(mem(ptr0, lane)), reg(root), lane);
                }
            }
        } else {
            for &out in outs.iter().rev() {
                if let SlpOutput::Store { root, ptr0, .. } = out {
                    forms::movdqu_xmmm128_xmm(e, RegMem::Mem(mem(ptr0, 0)), reg(root));
                }
            }
        }
        let nodes = &self.plan.nodes[..usize::from(self.plan.node_count)];
        for (i, &node) in nodes.iter().enumerate().rev() {
            let dst = self.regs[i];
            match node {
                SlpNode::LoadContig { ptr0, .. } if scalar => {
                    self.pack(e, dst, |l| RegMem::Mem(mem(ptr0, l)));
                }
                SlpNode::LoadContig { ptr0, .. } => {
                    forms::movdqu_xmm_xmmm128(e, dst, RegMem::Mem(mem(ptr0, 0)));
                }
                SlpNode::Pack(lanes) => self.pack(e, dst, |l| RegMem::Reg(self.inputs.get(lanes[usize::from(l)]))),
                SlpNode::Splat(r) if r.is_const() => {
                    let bits = self.ir.const_raw(r).expect("word constant") as u32;
                    if bits != 0 && bits & bits.wrapping_add(1) == 0 {
                        if bits != u32::MAX {
                            forms::psrld_xmm_imm8(e, dst, bits.leading_zeros() as u8);
                        }
                        forms::pcmpeqd_xmm_xmmm128(e, dst, RegMem::Reg(dst));
                    } else {
                        splat(e, dst, TMP);
                        e.mov_ri32(TMP, bits);
                    }
                }
                SlpNode::Splat(r) => splat(e, dst, self.inputs.get(r)),
                SlpNode::Un { op, a } => unary(e, op, dst, reg(a)),
                SlpNode::Bin { op, a, b } => binary(e, self.cap, op, dst, reg(a), reg(b)),
                SlpNode::ShiftImm { op, a, amount } => shift(e, op, dst, reg(a), amount),
            }
        }
    }

    fn checks(&self, e: &mut Emitter<'_>, max: Gpr, fail: u64) -> Result<(), AsmError> {
        let p = self.plan;
        let outs = &p.outputs[..usize::from(p.output_count)];
        let nodes = &p.nodes[..usize::from(p.node_count)];
        // Unsigned delta + 15 < 31 iff the two 16-byte windows intersect.
        let mut overlap = |a, b, same_ok| -> Result<(), AsmError> {
            let next = e.addr();
            e.jcc(Cond::B, fail).map_err(asm_error)?;
            e.alu_ri(Alu::Cmp, Width::W64, TMP, 31);
            e.alu_ri(Alu::Add, Width::W64, TMP, 15);
            if same_ok { e.jcc(Cond::E, next).map_err(asm_error)?; }
            e.alu_rr(Alu::Sub, Width::W64, TMP, self.inputs.get(b));
            e.mov_rr(Width::W64, TMP, self.inputs.get(a));
            Ok(())
        };
        for (i, (a, b)) in [(0, 1), (0, 2), (1, 2)].into_iter().enumerate() {
            if p.need_w_disjoint[i] && let (SlpOutput::Store { ptr0: x, .. }, SlpOutput::Store { ptr0: y, .. }) = (outs[a], outs[b]) {
                overlap(x, y, false)?;
            }
        }
        for &node in nodes {
            if let SlpNode::LoadContig { ptr0, span_check, .. } = node {
                for (&needed, &out) in span_check.iter().zip(outs) {
                    if needed && let SlpOutput::Store { ptr0: w, .. } = out {
                        overlap(ptr0, w, true)?;
                    }
                }
            }
        }
        // Each stream has an allocated ptr0. Group them by view without a
        // heap allocation, checking shared read/write mappings only once.
        let mut streams = [(IrRef(0), IrRef(0), IrRef(0)); 12];
        let mut n = 0;
        let mut add = |stream| {
            if !streams[..n].contains(&stream) {
                streams[n] = stream;
                n += 1;
            }
        };
        for &out in outs {
            if let SlpOutput::Store { view, first, ptr0, .. } = out { add((view, first, ptr0)); }
        }
        for &node in nodes {
            if let SlpNode::LoadContig { view, first, ptr0, .. } = node { add((view, first, ptr0)); }
        }
        let streams = &streams[..n];
        for (i, &(view, _, _)) in streams.iter().enumerate() {
            if streams[..i].iter().any(|s| s.0 == view) { continue; }
            for &(v, first, ptr) in &streams[i..] {
                if view != v { continue; }
                e.jcc(Cond::A, fail).map_err(asm_error)?;
                e.alu_rr(Alu::Cmp, Width::W64, TMP, max);
                e.jcc(Cond::B, fail).map_err(asm_error)?;
                e.alu_rr(Alu::Sub, Width::W64, TMP, self.inputs.get(first));
                e.mov_rr(Width::W64, TMP, self.inputs.get(ptr));
            }
            let view = self.inputs.get(view);
            e.shift_ri(Shift::Shl, Width::W64, max, 2);
            e.jcc(Cond::B, fail).map_err(asm_error)?;
            e.alu_ri(Alu::Sub, Width::W64, max, 4);
            e.mov_rm(Width::W64, max, Mem::base(view, Field::JsTaLength.offset() as i32));
            private(e, view, fail)?;
        }
        Ok(())
    }
}
