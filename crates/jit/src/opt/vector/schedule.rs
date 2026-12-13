//! Local 128-bit register allocation. Values never live across the packet boundary.

use super::slp::{MAX_SLP_NODES, SlpNode, SlpOutput, SlpPacket};
use super::{ElemMode, MAX_NODES, MapPlan, Node, Reject, VecBinOp, VecUnOp, VectorTarget};

pub(crate) const MAX_TEMP_SLOTS: usize = 8;
pub(crate) const MAX_SLP_SLOTS: usize = 12;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum VSlot {
    Temp(u8),
    Uniform(u8),
    Ramp,
}

pub(crate) struct DagSchedule {
    pub slot: [VSlot; MAX_NODES],
    pub peak_temps: u8,
}

pub(crate) struct SlpSchedule {
    pub slot: [u8; MAX_SLP_NODES],
    pub peak_q: u8,
}

/// Inputs are consumed before the output is written. Prefer reusing a dying
/// left operand: on two-address machines this saves a full-register copy.
fn assign<const N: usize>(
    n: usize,
    operands: impl Fn(usize) -> [Option<u8>; 2],
    mut last: [usize; N],
    slot: &mut [VSlot; N],
    limit: usize,
) -> Option<u8> {
    for i in 0..n {
        for a in operands(i).into_iter().flatten() {
            let end = &mut last[usize::from(a)];
            *end = (*end).max(i);
        }
    }
    let mut free = (1_u16 << limit) - 1;
    let mut peak = 0;
    for i in 0..n {
        if !matches!(slot[i], VSlot::Temp(_)) {
            continue;
        }
        let mut preferred = None;
        for a in operands(i).into_iter().flatten().map(usize::from) {
            if last[a] == i && let VSlot::Temp(t) = slot[a] {
                free |= 1 << t;
                preferred.get_or_insert(t);
            }
        }
        if free == 0 {
            return None;
        }
        let t = preferred.unwrap_or_else(|| free.trailing_zeros() as u8);
        free &= !(1 << t);
        peak = peak.max(t + 1);
        slot[i] = VSlot::Temp(t);
    }
    Some(peak)
}

pub(crate) fn schedule_dag(plan: &MapPlan) -> Option<DagSchedule> {
    let n = usize::from(plan.node_count);
    let mut slot = [VSlot::Temp(0); MAX_NODES];
    for (s, node) in slot.iter_mut().zip(&plan.nodes[..n]) {
        match *node {
            Node::Uniform(u) => *s = VSlot::Uniform(u),
            Node::Ramp => *s = VSlot::Ramp,
            _ => {}
        }
    }
    let operands = |i: usize| match plan.nodes[i] {
        Node::Un { a, .. } | Node::ShiftImm { a, .. } => [Some(a), None],
        Node::Bin { a, b, .. } => [Some(a), Some(b)],
        _ => [None; 2],
    };
    let peak_temps = assign(n, operands, [0; MAX_NODES], &mut slot, MAX_TEMP_SLOTS)?;
    Some(DagSchedule { slot, peak_temps })
}

pub(crate) fn schedule_slp_dag(pkt: &SlpPacket) -> Option<SlpSchedule> {
    let n = usize::from(pkt.node_count);
    let mut last = [0; MAX_SLP_NODES];
    for out in &pkt.outputs[..usize::from(pkt.output_count)] {
        let (SlpOutput::Store { root, .. } | SlpOutput::Scalar { root, .. }) = *out;
        last[usize::from(root)] = n;
    }
    let operands = |i: usize| match pkt.nodes[i] {
        SlpNode::Un { a, .. } | SlpNode::ShiftImm { a, .. } => [Some(a), None],
        SlpNode::Bin { a, b, .. } => [Some(a), Some(b)],
        _ => [None; 2],
    };
    let mut slots = [VSlot::Temp(0); MAX_SLP_NODES];
    let peak_q = assign(n, operands, last, &mut slots, MAX_SLP_SLOTS)?;
    let slot = slots.map(|s| match s {
        VSlot::Temp(t) => t,
        _ => unreachable!(),
    });
    Some(SlpSchedule { slot, peak_q })
}

impl VecBinOp {
    /// Excludes floating-point operations: the left NaN wins on SSE.
    pub(crate) fn can_swap(self) -> bool {
        matches!(self, Self::Add | Self::Mul | Self::Band | Self::Bor | Self::Bxor)
    }

    pub(super) fn copies<T: Eq>(self, dst: T, a: T, b: T, target: VectorTarget) -> Result<u32, Reject> {
        if self == Self::Mul && target == VectorTarget::Sse2 {
            return Err(Reject::Cost);
        }
        Ok(if dst == a || (dst == b && self.can_swap()) { 0 } else if dst == b { 2 } else { 1 })
    }
}

pub(super) fn map_copies(plan: &MapPlan, target: VectorTarget) -> Result<u32, Reject> {
    let sched = schedule_dag(plan).ok_or(Reject::Pressure)?;
    let reg = |a: u8| sched.slot[usize::from(a)];
    let mut copies = 0;
    for (i, node) in plan.nodes[..usize::from(plan.node_count)].iter().enumerate() {
        let dst = sched.slot[i];
        copies += match *node {
            Node::Un { op, a } => 1 + u32::from(op == VecUnOp::Neg && dst == reg(a)),
            Node::ShiftImm { a, .. } => u32::from(dst != reg(a)),
            Node::Bin { op, a, b } => op.copies(dst, reg(a), reg(b), target)?,
            _ => 0,
        };
    }
    Ok(if plan.mode == ElemMode::F64 { copies * 2 } else { copies })
}
