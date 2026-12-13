//! Bounded Superword-Level Parallelism (SLP) for 4-lane 32-bit word DAGs and 1–2 output
//! packets on AArch64.
//!
//! Targets independent 4-pattern word updates (such as 4-lane Myers bit-parallel Levenshtein
//! over SoA state or register-carried PHIs) without mutating the IR. Plans are validated
//! read-only at [`crate::asm::assemble`]:
//! - [`seed_stores`] collects contiguous 4-lane 32-bit `XSTORE` output bundles per guard-free
//!   region (up to 2 outputs);
//! - [`seed_phis`] collects 4-lane scalar `i64`/`i32`/`u32` PHI-update bundles (up to 2 outputs)
//!   when no store packet is seeded;
//! - [`grow`] builds an isomorphic 4-lane DAG with reuse, splats, contiguous load normalization
//!   (`eq[row + 0..3]`), commutative operand alignment, `WordDemand` shift-width verification,
//!   and cycle rejection;
//! - [`schedule`] verifies guard-free containment, external/snapshot use safety, no inter-bundle
//!   or external dependency cycles, preheader view safety, and output/read-write aliasing;
//! - [`cost_packet`] requires saving at least 4 instructions AND at least 20% after accounting
//!   for packs, splats, extracts, private-view checks, bounds checks, and span checks.

use crate::ir::ops::{XLOAD_ATOMIC, conv_dst, conv_src};
use crate::ir::{IrBuf, IrOp, IrRef, IrType, Operand, RID_SINK, RID_SUNK};
use crate::opt::narrow::WordDemand;

use super::{
    Reject, VecBinOp, VecShiftOp, VecUnOp, VectorTarget, check_view_graph, decode_shift_ki64, is_invariant,
    spans_apart_structural,
};

/// Maximum SLP packets planned in a single loop body.
pub(crate) const MAX_SLP_PACKETS: usize = 4;
/// Maximum vector tree nodes per SLP packet.
pub(crate) const MAX_SLP_NODES: usize = 48;
/// Maximum contiguous 4-lane store outputs per SLP packet (e.g. `pv`, `mv`, `hc`).
pub(crate) const MAX_SLP_STORE_OUTPUTS: usize = 3;
/// Maximum total outputs per SLP packet (up to 2 store + 2 scalar outputs).
pub(crate) const MAX_SLP_OUTPUTS: usize = 4;
/// Maximum suppressed scalar IR instructions per SLP packet.
pub(crate) const MAX_SLP_MEMBERS: usize = 224;
/// Maximum live scalar ALU instructions allowed in one packet (`<= 112`).
const MAX_PACKET_ALU_SCALARS: usize = 112;
/// Maximum non-NOP instructions scanned in a single guard-free region.
const MAX_REGION_INS: usize = 320;

/// One plan-local 4-lane 32-bit SLP node.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SlpNode {
    /// Contiguous 16-byte load `[ptr0, ptr0 + 16)` from a private 32-bit typed-array view.
    LoadContig {
        view: IrRef,
        first: IrRef,
        ptr0: IrRef,
        /// Whether lane 0..3 need a 16-byte span check against store output `o` (`0..3`).
        span_check: [bool; MAX_SLP_STORE_OUTPUTS],
    },
    /// Pack 4 scalar GPR lanes into one `.4s` vector (`ins`).
    Pack([IrRef; 4]),
    /// Broadcast one scalar GPR / constant into all 4 lanes (`dup.4s`).
    Splat(IrRef),
    /// Unary 4×32 op (`not.16b`, `neg.4s`).
    Un { op: VecUnOp, a: u8 },
    /// Binary 4×32 op (`add`/`sub`/`mul`/`and`/`orr`/`eor`).
    Bin { op: VecBinOp, a: u8, b: u8 },
    /// Immediate 4×32 shift (`shl`/`sshr`/`ushr`, `amount in 1..=31`).
    ShiftImm { op: VecShiftOp, a: u8, amount: u8 },
}

/// How a scalar `I64`/`I32`/`U32` output lane is extracted from a `.4s` lane.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ScalarExt {
    /// Sign-extend 32 -> 64 (`smov x, v.s[lane]`).
    Signed,
    /// Zero-extend 32 -> 64 (`umov w, v.s[lane]`).
    Unsigned,
}

/// One 4-lane output of an SLP packet.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SlpOutput {
    /// Contiguous 16-byte store to `[ptr0, ptr0 + 16)` of a private 32-bit typed-array view.
    Store {
        view: IrRef,
        first: IrRef,
        ptr0: IrRef,
        root: u8,
    },
    /// Four scalar output definitions extracted before their first consumer/guard.
    Scalar {
        refs: [IrRef; 4],
        ext: [ScalarExt; 4],
        root: u8,
    },
}

/// One validated, self-contained 4-lane SLP packet anchored at its last member instruction.
#[derive(Clone, Debug)]
pub(crate) struct SlpPacket {
    /// Last IR instruction of the packet; `Backend::ins` lowers the whole packet here.
    pub anchor: IrRef,
    /// Plan-local vector DAG in topological order (`nodes[..node_count]`).
    pub nodes: [SlpNode; MAX_SLP_NODES],
    pub node_count: u8,
    /// 1 or 2 four-lane outputs (`outputs[..output_count]`).
    pub outputs: [SlpOutput; MAX_SLP_OUTPUTS],
    pub output_count: u8,
    /// Sorted list of all scalar member instructions other than `anchor` (skipped once emitted).
    pub suppressed: [IrRef; MAX_SLP_MEMBERS],
    pub suppressed_count: u8,
    /// Subset of `suppressed` that are `Scalar` output refs (need `release_spill` when skipped).
    pub scalar_out_suppressed: [IrRef; 8],
    pub scalar_out_suppressed_count: u8,
    /// Unified program-order store schedule across all `Store` outputs as `(out_idx, lane)`,
    /// preserving exact cross-output interleaving on scalar fallback.
    pub store_schedule: [(u8, u8); 4 * MAX_SLP_STORE_OUTPUTS],
    pub store_schedule_len: u8,
    /// Runtime 16-byte disjointness flags for store output pairs `[(0, 1), (0, 2), (1, 2)]`.
    pub need_w_disjoint: [bool; 3],
    /// Number of ALU/shift vector nodes (`Un`/`Bin`/`ShiftImm`).
    pub alu_ops: u8,
    /// Whether `emit_packet` successfully emitted this packet.
    pub emitted: bool,
    /// Whether `emit_packet` declined due to register pressure (fall back to original scalar).
    pub declined: bool,
}

impl SlpPacket {
    /// Enumerates every external operand read by `emit_packet` at `anchor` (deduplicated).
    pub fn extra_uses(&self, r: IrRef, mut f: impl FnMut(IrRef)) {
        if r != self.anchor {
            return;
        }
        let mut seen = [IrRef(0); 48];
        let mut n = 0_usize;
        let mut emit = |arg: IrRef| {
            if n < seen.len() && !seen[..n].contains(&arg) {
                seen[n] = arg;
                n += 1;
                f(arg);
            }
        };
        for node in &self.nodes[..usize::from(self.node_count)] {
            match *node {
                SlpNode::LoadContig {
                    view, first, ptr0, ..
                } => {
                    emit(view);
                    emit(first);
                    emit(ptr0);
                }
                SlpNode::Pack(lanes) => {
                    for lane in lanes {
                        emit(lane);
                    }
                }
                SlpNode::Splat(s) => emit(s),
                SlpNode::Un { .. } | SlpNode::Bin { .. } | SlpNode::ShiftImm { .. } => {}
            }
        }
        for out in &self.outputs[..usize::from(self.output_count)] {
            if let SlpOutput::Store {
                view, first, ptr0, ..
            } = *out
            {
                emit(view);
                emit(first);
                emit(ptr0);
            }
        }
    }

    pub fn is_suppressed(&self, r: IrRef) -> bool {
        self.emitted && self.suppressed[..usize::from(self.suppressed_count)].binary_search(&r).is_ok()
    }

    pub fn is_scalar_out_suppressed(&self, r: IrRef) -> bool {
        self.emitted
            && self.scalar_out_suppressed[..usize::from(self.scalar_out_suppressed_count)]
                .contains(&r)
    }

    /// True if this packet touches memory (has any `LoadContig` or `Store` output).
    pub fn has_memory(&self) -> bool {
        self.nodes[..usize::from(self.node_count)]
            .iter()
            .any(|n| matches!(n, SlpNode::LoadContig { .. }))
            || self.outputs[..usize::from(self.output_count)]
                .iter()
                .any(|o| matches!(o, SlpOutput::Store { .. }))
    }
}

/// Complete SLP plan for a loop body (1..=4 disjoint packets).
#[derive(Clone, Debug)]
pub(crate) struct SlpPlan {
    pub packets: Vec<SlpPacket>,
}

impl SlpPlan {
    pub fn extra_uses(&self, r: IrRef, mut f: impl FnMut(IrRef)) {
        for p in &self.packets {
            if p.anchor == r {
                p.extra_uses(r, &mut f);
            }
        }
    }

    pub fn packet_at(&self, anchor: IrRef) -> Option<usize> {
        self.packets.iter().position(|p| p.anchor == anchor)
    }

    pub fn is_suppressed(&self, r: IrRef) -> bool {
        self.packets.iter().any(|p| p.is_suppressed(r))
    }

    pub fn is_scalar_out_suppressed(&self, r: IrRef) -> bool {
        self.packets.iter().any(|p| p.is_scalar_out_suppressed(r))
    }
}

/// Canonical normalized 32-bit typed-array address:
/// `first + ((base0 + base1 + const_off) << 2)`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct NormAddr {
    view: IrRef,
    first: IrRef,
    /// Sorted pair of up to 2 dynamic `i64` index terms (`IrRef(0)` = absent).
    base: [IrRef; 2],
    /// Constant element offset.
    const_off: i64,
}

impl NormAddr {
    fn key(self) -> (IrRef, [IrRef; 2]) {
        (self.first, self.base)
    }
}

/// Strips transparent unguarded 32<->64 `CONV`s (`i32.i64`, `u32.i64`, `i64.i32`, `i64.u32`).
fn strip_w32_conv(ir: &IrBuf, mut r: IrRef, floor: IrRef) -> IrRef {
    for _ in 0..4 {
        if r.is_const() || r <= floor {
            break;
        }
        let ins = ir.ins(r);
        if ins.op() != IrOp::CONV || ins.t.is_guard() {
            break;
        }
        let src = conv_src(ins.op2).base();
        let dst = conv_dst(ins.op2).base();
        let ok = matches!(
            (src, dst),
            (IrType::I32 | IrType::U32, IrType::I64)
                | (IrType::I64, IrType::I32 | IrType::U32)
        );
        if !ok {
            break;
        }
        r = ins.ref1();
    }
    r
}

/// Decomposes an `i64` index expression into `(up to 2 dynamic terms, constant offset)`.
fn decompose_i64_index(ir: &IrBuf, r: IrRef, terms: &mut Vec<IrRef>, c: &mut i64, depth: u8) -> bool {
    if depth == 0 {
        return false;
    }
    if r.is_const() {
        if ir.op(r) == IrOp::KI64
            && ir.ty(r).base() == IrType::I64
            && let Some(raw) = ir.const_raw(r)
        {
            let Some(next) = c.checked_add(raw as i64) else {
                return false;
            };
            *c = next;
            return true;
        }
        return false;
    }
    let ins = ir.ins(r);
    if ins.op() == IrOp::ADD && !ins.t.is_guard() && ins.t.base() == IrType::I64 {
        return decompose_i64_index(ir, ins.ref1(), terms, c, depth - 1)
            && decompose_i64_index(ir, ins.ref2(), terms, c, depth - 1);
    }
    if terms.len() >= 2 {
        return false;
    }
    terms.push(r);
    true
}

/// Normalizes a 32-bit element address `ptr` to `(view, first, sorted base terms, const_off)`.
/// Handles:
/// - `first` (offset 0)
/// - `ADD.ptr(first, KI64 (4*k))`
/// - `ADD.ptr(first, BSHL.i64(idx_expr, 2))`
/// - `ADD.ptr(ADD.ptr(first, BSHL.i64(row, 2)), BSHL.i64(off, 2))` (reassociated row base!)
fn normalize_w32_addr(ir: &IrBuf, lp: IrRef, ptr: IrRef) -> Option<NormAddr> {
    let mut cur = ptr;
    let mut terms = Vec::with_capacity(4);
    let mut const_off = 0_i64;
    let mut first = None;

    for _ in 0..4 {
        if cur.is_const() {
            return None;
        }
        if cur < lp && check_view_graph(ir, lp, IrRef(0), cur).is_ok() {
            first = Some(cur);
            break;
        }
        let ins = ir.ins(cur);
        if ins.op() != IrOp::ADD || ins.t.base() != IrType::PTR || ins.t.is_guard() {
            return None;
        }
        let (a, b) = (ins.ref1(), ins.ref2());
        let (p_side, off_side) = if ir.ty(a).base() == IrType::PTR {
            (a, b)
        } else if ir.ty(b).base() == IrType::PTR {
            (b, a)
        } else {
            return None;
        };
        // Decode `off_side` as byte offset (must be a multiple of 4).
        if off_side.is_const() {
            if ir.op(off_side) != IrOp::KI64 {
                return None;
            }
            let bytes = ir.const_raw(off_side)? as i64;
            if bytes % 4 != 0 {
                return None;
            }
            const_off = const_off.checked_add(bytes / 4)?;
        } else {
            let oins = ir.ins(off_side);
            if oins.op() != IrOp::BSHL
                || oins.t.is_guard()
                || oins.t.base() != IrType::I64
                || decode_shift_ki64(ir, oins.ref2()) != Some(2)
            {
                return None;
            }
            if !decompose_i64_index(ir, oins.ref1(), &mut terms, &mut const_off, 4) {
                return None;
            }
        }
        cur = p_side;
    }

    let first = first?;
    if terms.len() > 2 {
        return None;
    }
    let (view, _) = check_view_graph(ir, lp, IrRef(0), first).ok()?;
    terms.sort_unstable();
    let base = [
        terms.first().copied().unwrap_or(IrRef(0)),
        terms.get(1).copied().unwrap_or(IrRef(0)),
    ];
    Some(NormAddr {
        view,
        first,
        base,
        const_off,
    })
}

/// One guard-free region `[start ..= end]` inside the loop body.
#[derive(Clone, Copy, Debug)]
struct Region {
    start: IrRef,
    end: IrRef,
}

/// Partitions `(lp+1 .. poll)` into maximal guard-free, call-free, barrier-free regions.
fn find_guard_free_regions(ir: &IrBuf, lp: IrRef, poll: IrRef) -> Vec<Region> {
    let mut regions = Vec::new();
    let mut seg_start: Option<IrRef> = None;
    let mut seg_non_nop = 0_usize;

    for raw in (lp.0 + 1)..poll.0 {
        let r = IrRef(raw);
        let ins = ir.ins(r);
        let op = ins.op();
        if op == IrOp::NOP {
            continue;
        }
        let barrier = ins.t.is_guard()
            || op.is_call_point()
            || op.is_atomic()
            || matches!(op, IrOp::OBAR | IrOp::ABAR | IrOp::PROF | IrOp::POLL | IrOp::RENAME)
            || (ir.sink_tags && matches!(ins.r(), RID_SINK | RID_SUNK));
        if barrier {
            if let Some(s) = seg_start.take()
                && seg_non_nop >= 8
            {
                regions.push(Region {
                    start: s,
                    end: IrRef(raw - 1),
                });
            }
            seg_non_nop = 0;
        } else {
            if seg_start.is_none() {
                seg_start = Some(r);
            }
            seg_non_nop += 1;
        }
    }
    if let Some(s) = seg_start
        && seg_non_nop >= 8
    {
        regions.push(Region {
            start: s,
            end: IrRef(poll.0 - 1),
        });
    }
    regions
}

/// Computes which snapshots can actually exit (cover at least one guarded instruction).
fn exiting_snaps(ir: &IrBuf) -> Vec<bool> {
    let snaps = ir.snaps();
    let mut exits = vec![false; snaps.len()];
    for r in ir.inst_refs() {
        if ir.ty(r).is_guard()
            && let Some(sid) = ir.snapshot_at(r)
        {
            exits[sid as usize] = true;
        }
    }
    exits
}

/// Contiguous 4-lane store seed discovered by [`seed_stores`].
#[derive(Clone, Copy, Debug)]
struct StoreSeed {
    addr0: NormAddr,
    ptr0: IrRef,
    stores: [IrRef; 4],
    vals: [IrRef; 4],
}

/// Seeds up to 2 contiguous 4-lane 32-bit `XSTORE` groups in a guard-free region.
fn seed_stores(ir: &IrBuf, lp: IrRef, region: Region) -> Vec<StoreSeed> {
    struct RawStore {
        r: IrRef,
        ptr: IrRef,
        val: IrRef,
        addr: NormAddr,
    }
    let mut raw_stores = Vec::new();
    for raw in region.start.0..=region.end.0 {
        let r = IrRef(raw);
        let ins = ir.ins(r);
        if ins.op() != IrOp::XSTORE || ins.t.is_guard() {
            continue;
        }
        let val = ins.ref2();
        if !matches!(ir.ty(val).base(), IrType::I32 | IrType::U32) {
            continue;
        }
        if let Some(addr) = normalize_w32_addr(ir, lp, ins.ref1()) {
            raw_stores.push(RawStore {
                r,
                ptr: ins.ref1(),
                val,
                addr,
            });
        }
    }

    let mut seeds = Vec::new();
    let mut used = vec![false; raw_stores.len()];
    for i in 0..raw_stores.len() {
        if seeds.len() >= MAX_SLP_STORE_OUTPUTS {
            break;
        }
        if used[i] {
            continue;
        }
        let key = raw_stores[i].addr.key();
        // Collect all unused stores matching this (first, base) key.
        let mut group: Vec<usize> = (i..raw_stores.len())
            .filter(|&j| !used[j] && raw_stores[j].addr.key() == key)
            .collect();
        if group.len() < 4 {
            continue;
        }
        // Sort by const_off and look for a consecutive run c, c+1, c+2, c+3.
        group.sort_by_key(|&j| raw_stores[j].addr.const_off);
        for win in group.windows(4) {
            let c0 = raw_stores[win[0]].addr.const_off;
            if c0.checked_add(1) == Some(raw_stores[win[1]].addr.const_off)
                && c0.checked_add(2) == Some(raw_stores[win[2]].addr.const_off)
                && c0.checked_add(3) == Some(raw_stores[win[3]].addr.const_off)
            {
                for lane in 0..4 {
                    used[win[lane]] = true;
                }
                seeds.push(StoreSeed {
                    addr0: raw_stores[win[0]].addr,
                    ptr0: raw_stores[win[0]].ptr,
                    stores: [
                        raw_stores[win[0]].r,
                        raw_stores[win[1]].r,
                        raw_stores[win[2]].r,
                        raw_stores[win[3]].r,
                    ],
                    vals: [
                        raw_stores[win[0]].val,
                        raw_stores[win[1]].val,
                        raw_stores[win[2]].val,
                        raw_stores[win[3]].val,
                    ],
                });
                break;
            }
        }
    }
    seeds
}

/// Scalar 4-lane output seed discovered by [`seed_phis`].
#[derive(Clone, Copy, Debug)]
struct ScalarSeed {
    refs: [IrRef; 4],
    ext: [ScalarExt; 4],
}

/// Checks whether an `I64` PHI `(lref, rref)` only has low-32 observers (all exiting
/// snapshots tag it `SnapEntry::I32`, and all body consumers are unguarded low-32 ops).
fn phi_low32_ext(
    ir: &IrBuf,
    lp: IrRef,
    exiting: &[bool],
    demand: &WordDemand,
    lref: IrRef,
    rref: IrRef,
) -> Option<ScalarExt> {
    match ir.ty(rref).base() {
        IrType::I32 => return Some(ScalarExt::Signed),
        IrType::U32 => return Some(ScalarExt::Unsigned),
        IrType::I64 => {}
        _ => return None,
    }
    if demand.is_i32(ir, rref) {
        return Some(ScalarExt::Signed);
    }
    if demand.is_u32(ir, rref) {
        return Some(ScalarExt::Unsigned);
    }
    // Transitive low-32 demand proof across all consumers and exiting snapshots:
    // every value transitively fed by `lref`/`rref` must either be narrowed via an unguarded
    // `i64 -> i32|u32` `CONV` or stay within low-32-only operations and `SnapEntry::I32` exits.
    let mut visited: Vec<IrRef> = Vec::with_capacity(16);
    let mut worklist: Vec<IrRef> = Vec::with_capacity(16);
    for seed in [lref, rref] {
        if !seed.is_const() && !visited.contains(&seed) {
            visited.push(seed);
            worklist.push(seed);
        }
    }
    while let Some(cur) = worklist.pop() {
        for raw in (lp.0 + 1)..ir.nins().0 {
            let r = IrRef(raw);
            let ins = ir.ins(r);
            let op = ins.op();
            if op == IrOp::NOP {
                continue;
            }
            let info = op.info();
            let r1 = info.op1 == Operand::Ref && ins.ref1() == cur;
            let r2 = info.op2 == Operand::Ref && ins.ref2() == cur;
            if !r1 && !r2 {
                continue;
            }
            if op == IrOp::PHI {
                if ins.t.base() != IrType::I64 {
                    return None;
                }
                for peer in [ins.ref1(), ins.ref2()] {
                    if !peer.is_const() && !visited.contains(&peer) {
                        if visited.len() >= 128 {
                            return None;
                        }
                        visited.push(peer);
                        worklist.push(peer);
                    }
                }
                continue;
            }
            if ins.t.is_guard() {
                return None;
            }
            match op {
                IrOp::CONV => {
                    if conv_src(ins.op2).base() == IrType::I64
                        && matches!(conv_dst(ins.op2).base(), IrType::I32 | IrType::U32)
                    {
                        // Narrowing to 32 bits terminates the low-32 demand chain.
                        continue;
                    }
                    return None;
                }
                IrOp::ADD | IrOp::SUB | IrOp::MUL | IrOp::BAND | IrOp::BOR | IrOp::BXOR
                | IrOp::BNOT | IrOp::NEG => {
                    if ins.t.base() != IrType::I64 {
                        return None;
                    }
                }
                IrOp::BSHL => {
                    if ins.t.base() != IrType::I64
                        || r2
                        || decode_shift_ki64(ir, ins.ref2()).is_none()
                    {
                        return None;
                    }
                }
                _ => return None,
            }
            // If `WordDemand` already proved this intermediate node is low-32-only, no need to
            // trace past it; otherwise continue tracing all of its consumers.
            if !demand.is_i32(ir, r) && !demand.is_u32(ir, r) && !visited.contains(&r) {
                if visited.len() >= 128 {
                    return None;
                }
                visited.push(r);
                worklist.push(r);
            }
        }
    }
    // Every exiting snapshot referencing any visited ref must be tagged `SnapEntry::I32`.
    for (sid, &can_exit) in exiting.iter().enumerate() {
        if !can_exit {
            continue;
        }
        for (_, entry) in crate::ir::snap::records(ir.snap_entries(sid as u32)) {
            if entry.is_norestore() {
                continue;
            }
            let v = entry.value();
            if visited.contains(&v) && (!entry.is_i32() || entry.is_store()) {
                return None;
            }
        }
    }
    Some(ScalarExt::Signed)
}

/// Seeds up to 2 four-lane scalar word-update bundles feeding loop `PHI`s from `region`.
fn seed_phis(
    ir: &IrBuf,
    lp: IrRef,
    poll: IrRef,
    region: Region,
    exiting: &[bool],
    demand: &WordDemand,
) -> Vec<ScalarSeed> {
    let mut candidates: Vec<(IrOp, IrRef, ScalarExt)> = Vec::new();
    for raw in (poll.0 + 1)..ir.nins().0 {
        let r = IrRef(raw);
        let ins = ir.ins(r);
        if ins.op() != IrOp::PHI || ins.t.is_guard() {
            continue;
        }
        let (lref, rref) = (ins.ref1(), ins.ref2());
        if rref < region.start || rref > region.end {
            continue;
        }
        let Some(ext) = phi_low32_ext(ir, lp, exiting, demand, lref, rref) else {
            continue;
        };
        let core = strip_w32_conv(ir, rref, IrRef(region.start.0.saturating_sub(1)));
        if core < region.start || core > region.end {
            continue;
        }
        let op = ir.op(core);
        if is_slp_word_op(op) && !ir.ty(core).is_guard() {
            candidates.push((op, rref, ext));
        }
    }

    // Group by root opcode while preserving ascending ref order (lane order 0..3).
    let mut seeds = Vec::new();
    let mut used = vec![false; candidates.len()];
    for i in 0..candidates.len() {
        if seeds.len() >= 2 {
            break;
        }
        if used[i] {
            continue;
        }
        let op = candidates[i].0;
        let mut group: Vec<usize> = (i..candidates.len())
            .filter(|&j| !used[j] && candidates[j].0 == op)
            .collect();
        if group.len() < 4 {
            continue;
        }
        group.sort_by_key(|&j| candidates[j].1);
        // Require 4 pairwise distinct refs.
        group.dedup_by_key(|j| candidates[*j].1);
        if group.len() < 4 {
            continue;
        }
        // Take first 4 matching PHI roots.
        let g = [group[0], group[1], group[2], group[3]];
        for &idx in &g {
            used[idx] = true;
        }
        seeds.push(ScalarSeed {
            refs: [
                candidates[g[0]].1,
                candidates[g[1]].1,
                candidates[g[2]].1,
                candidates[g[3]].1,
            ],
            ext: [
                candidates[g[0]].2,
                candidates[g[1]].2,
                candidates[g[2]].2,
                candidates[g[3]].2,
            ],
        });
    }
    seeds
}

const fn is_slp_word_op(op: IrOp) -> bool {
    matches!(
        op,
        IrOp::ADD
            | IrOp::SUB
            | IrOp::MUL
            | IrOp::BAND
            | IrOp::BOR
            | IrOp::BXOR
            | IrOp::BNOT
            | IrOp::NEG
            | IrOp::BSHL
            | IrOp::BSAR
            | IrOp::BSHR
    )
}

const fn is_commutative_word_op(op: IrOp) -> bool {
    matches!(op, IrOp::ADD | IrOp::MUL | IrOp::BAND | IrOp::BOR | IrOp::BXOR)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadMode {
    /// No `LoadContig` (pure-arithmetic scalar packets).
    None,
    /// Only allow `LoadContig` on views already checked by `StoreOut`.
    WriteViewsOnly,
    /// Allow `LoadContig` on any contiguous 32-bit typed-array load.
    All,
}

/// Builder state for [`grow`].
struct Grower<'a> {
    ir: &'a IrBuf,
    lp: IrRef,
    region: Region,
    demand: &'a WordDemand,
    load_mode: LoadMode,
    write_views: [IrRef; MAX_SLP_STORE_OUTPUTS],
    write_view_count: usize,
    nodes: [SlpNode; MAX_SLP_NODES],
    node_count: usize,
    /// Memoized normalized 4-lane tuples -> node_id.
    memo: Vec<([IrRef; 4], u8)>,
    /// Normalized LoadContig address metadata per node index (for alias classification).
    load_addrs: [Option<NormAddr>; MAX_SLP_NODES],
    /// Scalar IR refs absorbed by the grown DAG (including transparent CONVs).
    members: Vec<IrRef>,
    /// Active recursion stack for cycle detection.
    visiting: Vec<[IrRef; 4]>,
    /// Scalar ALU instruction count (`4 * alu_ops`).
    alu_scalars: usize,
}

impl<'a> Grower<'a> {
    fn new(
        ir: &'a IrBuf,
        lp: IrRef,
        region: Region,
        demand: &'a WordDemand,
        load_mode: LoadMode,
        store_seeds: &[StoreSeed],
    ) -> Self {
        let mut write_views = [IrRef(0); MAX_SLP_STORE_OUTPUTS];
        for (i, s) in store_seeds.iter().enumerate() {
            write_views[i] = s.addr0.view;
        }
        Self {
            ir,
            lp,
            region,
            demand,
            load_mode,
            write_views,
            write_view_count: store_seeds.len(),
            nodes: [SlpNode::Splat(IrRef(0)); MAX_SLP_NODES],
            node_count: 0,
            memo: Vec::new(),
            load_addrs: [None; MAX_SLP_NODES],
            members: Vec::new(),
            visiting: Vec::new(),
            alu_scalars: 0,
        }
    }

    fn push_node(&mut self, node: SlpNode, key: Option<[IrRef; 4]>) -> Result<u8, Reject> {
        if self.node_count >= MAX_SLP_NODES {
            return Err(Reject::Shape);
        }
        let id = self.node_count as u8;
        self.nodes[self.node_count] = node;
        self.node_count += 1;
        if let Some(k) = key {
            self.memo.push((k, id));
        }
        Ok(id)
    }

    fn add_member_chain(&mut self, mut r: IrRef, stop_at: IrRef) {
        for _ in 0..5 {
            if r >= self.region.start && r <= self.region.end {
                self.members.push(r);
            }
            if r == stop_at || r.is_const() {
                break;
            }
            r = self.ir.ins(r).ref1();
        }
    }

    /// Adds transparent `CONV` wrappers strictly above `stop_at` without adding `stop_at` itself.
    fn add_conv_wrappers(&mut self, mut r: IrRef, stop_at: IrRef) {
        for _ in 0..5 {
            if r == stop_at || r.is_const() {
                break;
            }
            if r >= self.region.start && r <= self.region.end {
                self.members.push(r);
            }
            r = self.ir.ins(r).ref1();
        }
    }

    fn in_region(&self, r: IrRef) -> bool {
        !r.is_const() && r >= self.region.start && r <= self.region.end
    }

    /// Recursively grows a 4-lane vector DAG for `orig_lanes`.
    fn grow(&mut self, orig_lanes: [IrRef; 4]) -> Result<u8, Reject> {
        let floor = IrRef(self.region.start.0.saturating_sub(1));
        let lanes = [
            strip_w32_conv(self.ir, orig_lanes[0], floor),
            strip_w32_conv(self.ir, orig_lanes[1], floor),
            strip_w32_conv(self.ir, orig_lanes[2], floor),
            strip_w32_conv(self.ir, orig_lanes[3], floor),
        ];

        // 1. Memoized reuse.
        if let Some(&(_, id)) = self.memo.iter().find(|&&(k, _)| k == lanes) {
            for l in 0..4 {
                if orig_lanes[l] != lanes[l] {
                    self.add_conv_wrappers(orig_lanes[l], lanes[l]);
                }
            }
            return Ok(id);
        }

        // 2. Cycle detection on active recursion stack.
        if self.visiting.iter().any(|&v| {
            v == lanes || lanes.iter().any(|&x| self.in_region(x) && v.contains(&x))
        }) {
            return Err(Reject::Dependence);
        }

        // 3. Splat: all 4 lanes equal (or equal low-32 constants).
        let all_same_ref = lanes[0] == lanes[1] && lanes[1] == lanes[2] && lanes[2] == lanes[3];
        let all_same_k32 = lanes.iter().all(|&r| {
            r.is_const()
                && self.ir.op(r) == IrOp::KI64
                && self.ir.const_raw(r).map(|v| v as u32)
                    == self.ir.const_raw(lanes[0]).map(|v| v as u32)
        });
        if (all_same_ref && !self.in_region(lanes[0])) || all_same_k32 {
            return self.push_node(SlpNode::Splat(lanes[0]), Some(lanes));
        }

        // 4. Contiguous 4-lane 32-bit XLOAD inside the guard-free region.
        if self.load_mode != LoadMode::None && lanes.iter().all(|&r| self.in_region(r)) {
            let all_xload = lanes.iter().all(|&r| {
                let ins = self.ir.ins(r);
                ins.op() == IrOp::XLOAD
                    && !ins.t.is_guard()
                    && ins.op2 == 2
                    && matches!(ins.t.base(), IrType::I32 | IrType::U32)
            });
            if all_xload && all_distinct(lanes) {
                let addrs = [
                    normalize_w32_addr(self.ir, self.lp, self.ir.ins(lanes[0]).ref1()),
                    normalize_w32_addr(self.ir, self.lp, self.ir.ins(lanes[1]).ref1()),
                    normalize_w32_addr(self.ir, self.lp, self.ir.ins(lanes[2]).ref1()),
                    normalize_w32_addr(self.ir, self.lp, self.ir.ins(lanes[3]).ref1()),
                ];
                if let [Some(a0), Some(a1), Some(a2), Some(a3)] = addrs
                    && a0.key() == a1.key()
                    && a0.key() == a2.key()
                    && a0.key() == a3.key()
                    && a0.const_off.checked_add(1) == Some(a1.const_off)
                    && a0.const_off.checked_add(2) == Some(a2.const_off)
                    && a0.const_off.checked_add(3) == Some(a3.const_off)
                    && (self.load_mode == LoadMode::All
                        || self.write_views[..self.write_view_count].contains(&a0.view))
                {
                    for l in 0..4 {
                        self.add_member_chain(orig_lanes[l], lanes[l]);
                    }
                    let id = self.push_node(
                        SlpNode::LoadContig {
                            view: a0.view,
                            first: a0.first,
                            ptr0: self.ir.ins(lanes[0]).ref1(),
                            span_check: [false; MAX_SLP_STORE_OUTPUTS],
                        },
                        Some(lanes),
                    )?;
                    self.load_addrs[usize::from(id)] = Some(a0);
                    return Ok(id);
                }
            }
        }

        // 5. Isomorphic 4-lane word ALU/shift op inside the guard-free region.
        let op0 = if self.in_region(lanes[0]) {
            Some(self.ir.op(lanes[0]))
        } else {
            None
        };
        if let Some(op) = op0
            && is_slp_word_op(op)
            && all_distinct(lanes)
            && lanes.iter().all(|&r| {
                self.in_region(r)
                    && self.ir.op(r) == op
                    && !self.ir.ty(r).is_guard()
                    && self.ir.ty(r).base() == IrType::I64
            })
        {
            self.visiting.push(lanes);
            let res = self.grow_word_op(op, orig_lanes, lanes);
            self.visiting.pop();
            if let Ok(id) = res {
                return Ok(id);
            }
            if matches!(res, Err(Reject::Dependence)) {
                return res;
            }
            // Fall through to Pack only if operands are external to the region.
        }

        // 6. Fallback leaf: Pack 4 scalar GPR lanes (must be available outside absorbed members).
        // Check that all 4 packed refs have valid integer types.
        for &r in &lanes {
            if !matches!(self.ir.ty(r).base(), IrType::I64 | IrType::I32 | IrType::U32) {
                return Err(Reject::Shape);
            }
        }
        self.push_node(SlpNode::Pack(lanes), Some(lanes))
    }

    fn grow_word_op(
        &mut self,
        op: IrOp,
        orig_lanes: [IrRef; 4],
        lanes: [IrRef; 4],
    ) -> Result<u8, Reject> {
        if self.alu_scalars + 4 > MAX_PACKET_ALU_SCALARS {
            return Err(Reject::Shape);
        }

        match op {
            IrOp::BNOT | IrOp::NEG => {
                let a_lanes = [
                    self.ir.ins(lanes[0]).ref1(),
                    self.ir.ins(lanes[1]).ref1(),
                    self.ir.ins(lanes[2]).ref1(),
                    self.ir.ins(lanes[3]).ref1(),
                ];
                let a = self.grow(a_lanes)?;
                for l in 0..4 {
                    self.add_member_chain(orig_lanes[l], lanes[l]);
                }
                self.alu_scalars += 4;
                let uop = if op == IrOp::BNOT {
                    VecUnOp::Bnot
                } else {
                    VecUnOp::Neg
                };
                self.push_node(SlpNode::Un { op: uop, a }, Some(lanes))
            }
            IrOp::BSHL | IrOp::BSAR | IrOp::BSHR => {
                let sh0 = decode_shift_ki64(self.ir, self.ir.ins(lanes[0]).ref2())
                    .ok_or(Reject::Shape)?;
                for &r in &lanes[1..] {
                    if decode_shift_ki64(self.ir, self.ir.ins(r).ref2()) != Some(sh0) {
                        return Err(Reject::Shape);
                    }
                }
                let a_lanes = [
                    self.ir.ins(lanes[0]).ref1(),
                    self.ir.ins(lanes[1]).ref1(),
                    self.ir.ins(lanes[2]).ref1(),
                    self.ir.ins(lanes[3]).ref1(),
                ];
                if sh0 > 0 && matches!(op, IrOp::BSAR | IrOp::BSHR) {
                    for &ar in &a_lanes {
                        let ok = if op == IrOp::BSAR {
                            self.demand.is_i32(self.ir, ar)
                        } else {
                            self.demand.is_u32(self.ir, ar)
                        };
                        if !ok {
                            return Err(Reject::Shape);
                        }
                    }
                }
                let a = self.grow(a_lanes)?;
                for l in 0..4 {
                    self.add_member_chain(orig_lanes[l], lanes[l]);
                }
                if sh0 == 0 {
                    self.memo.push((lanes, a));
                    return Ok(a);
                }
                self.alu_scalars += 4;
                let sop = match op {
                    IrOp::BSHL => VecShiftOp::Shl,
                    IrOp::BSAR => VecShiftOp::Sshr,
                    IrOp::BSHR => VecShiftOp::Ushr,
                    _ => unreachable!(),
                };
                self.push_node(
                    SlpNode::ShiftImm {
                        op: sop,
                        a,
                        amount: sh0,
                    },
                    Some(lanes),
                )
            }
            IrOp::ADD | IrOp::SUB | IrOp::MUL | IrOp::BAND | IrOp::BOR | IrOp::BXOR => {
                let mut lhs = [
                    self.ir.ins(lanes[0]).ref1(),
                    self.ir.ins(lanes[1]).ref1(),
                    self.ir.ins(lanes[2]).ref1(),
                    self.ir.ins(lanes[3]).ref1(),
                ];
                let mut rhs = [
                    self.ir.ins(lanes[0]).ref2(),
                    self.ir.ins(lanes[1]).ref2(),
                    self.ir.ins(lanes[2]).ref2(),
                    self.ir.ins(lanes[3]).ref2(),
                ];
                if is_commutative_word_op(op) {
                    orient_commutative(self.ir, self.lp, self.region, &mut lhs, &mut rhs);
                }
                let a = self.grow(lhs)?;
                let b = self.grow(rhs)?;
                for l in 0..4 {
                    self.add_member_chain(orig_lanes[l], lanes[l]);
                }
                self.alu_scalars += 4;
                let bop = match op {
                    IrOp::ADD => VecBinOp::Add,
                    IrOp::SUB => VecBinOp::Sub,
                    IrOp::MUL => VecBinOp::Mul,
                    IrOp::BAND => VecBinOp::Band,
                    IrOp::BOR => VecBinOp::Bor,
                    IrOp::BXOR => VecBinOp::Bxor,
                    _ => unreachable!(),
                };
                self.push_node(SlpNode::Bin { op: bop, a, b }, Some(lanes))
            }
            _ => Err(Reject::Shape),
        }
    }
}

/// Orients per-lane operands `(lhs[l], rhs[l])` for commutative integer ops to align matching
/// splats, contiguous loads, or identical producer opcodes with lane 0.
fn orient_commutative(
    ir: &IrBuf,
    lp: IrRef,
    region: Region,
    lhs: &mut [IrRef; 4],
    rhs: &mut [IrRef; 4],
) {
    let floor = IrRef(region.start.0.saturating_sub(1));
    let l0 = strip_w32_conv(ir, lhs[0], floor);
    let r0 = strip_w32_conv(ir, rhs[0], floor);

    let score = |a: IrRef, b: IrRef, target_a: IrRef, target_b: IrRef| -> i32 {
        let mut s = 0_i32;
        if a == target_a {
            s += 4;
        }
        if b == target_b {
            s += 4;
        }
        if !a.is_const() && !target_a.is_const() && ir.op(a) == ir.op(target_a) {
            s += 2;
        }
        if !b.is_const() && !target_b.is_const() && ir.op(b) == ir.op(target_b) {
            s += 2;
        }
        if a.is_const() == target_a.is_const() {
            s += 1;
        }
        if b.is_const() == target_b.is_const() {
            s += 1;
        }
        if is_invariant(lp, IrRef(0), a) == is_invariant(lp, IrRef(0), target_a) {
            s += 1;
        }
        if is_invariant(lp, IrRef(0), b) == is_invariant(lp, IrRef(0), target_b) {
            s += 1;
        }
        s
    };

    for l in 1..4 {
        let al = strip_w32_conv(ir, lhs[l], floor);
        let bl = strip_w32_conv(ir, rhs[l], floor);
        let keep = score(al, bl, l0, r0);
        let swap = score(bl, al, l0, r0);
        if swap > keep {
            core::mem::swap(&mut lhs[l], &mut rhs[l]);
        }
    }
}

fn all_distinct(r: [IrRef; 4]) -> bool {
    r[0] != r[1]
        && r[0] != r[2]
        && r[0] != r[3]
        && r[1] != r[2]
        && r[1] != r[3]
        && r[2] != r[3]
}

/// Validates scheduling legality, external uses, memory ordering, cycle freedom, preheader
/// view safety, and alias checks for a grown packet, returning an assembled [`SlpPacket`].
#[allow(clippy::too_many_arguments)]
fn schedule(
    ir: &IrBuf,
    lp: IrRef,
    region: Region,
    exiting: &[bool],
    grower: &Grower<'_>,
    store_seeds: &[StoreSeed],
    scalar_seeds: &[ScalarSeed],
    root_nodes: &[u8],
) -> Result<SlpPacket, Reject> {
    let mut members = grower.members.clone();
    for seed in store_seeds {
        members.extend_from_slice(&seed.stores);
    }
    members.sort_unstable();
    members.dedup();
    if members.is_empty() || members.len() > MAX_SLP_MEMBERS + 1 {
        return Err(Reject::Shape);
    }

    let min_r = members[0];
    let anchor = *members.last().unwrap();
    if min_r < region.start || anchor > region.end {
        return Err(Reject::Shape);
    }

    let is_member = |r: IrRef| members.binary_search(&r).is_ok();

    // Collect scalar output refs (the ONLY members allowed to be used after `anchor`).
    let mut scalar_out_refs = [IrRef(0); 8];
    let mut scalar_out_count = 0_usize;
    for seed in scalar_seeds {
        for &r in &seed.refs {
            if scalar_out_refs[..scalar_out_count].contains(&r) {
                return Err(Reject::Shape);
            }
            scalar_out_refs[scalar_out_count] = r;
            scalar_out_count += 1;
        }
    }
    let is_scalar_out = |r: IrRef| scalar_out_refs[..scalar_out_count].contains(&r);

    // 1. Check all Pack/Splat/Load/Store external inputs do NOT belong to `members`.
    let mut ext_inputs: Vec<IrRef> = Vec::new();
    for node in &grower.nodes[..grower.node_count] {
        match *node {
            SlpNode::Pack(lanes) => {
                for &x in &lanes {
                    if is_member(x) || x >= anchor {
                        return Err(Reject::Dependence);
                    }
                    ext_inputs.push(x);
                }
            }
            SlpNode::Splat(s) => {
                if is_member(s) || s >= anchor {
                    return Err(Reject::Dependence);
                }
                ext_inputs.push(s);
            }
            SlpNode::LoadContig {
                view, first, ptr0, ..
            } => {
                for x in [view, first, ptr0] {
                    if is_member(x) || x >= anchor {
                        return Err(Reject::Dependence);
                    }
                    ext_inputs.push(x);
                }
            }
            SlpNode::Un { .. } | SlpNode::Bin { .. } | SlpNode::ShiftImm { .. } => {}
        }
    }
    for seed in store_seeds {
        for x in [seed.addr0.view, seed.addr0.first, seed.ptr0] {
            if is_member(x) || x >= anchor {
                return Err(Reject::Dependence);
            }
            ext_inputs.push(x);
        }
    }

    // 2. Check no external cycle: no non-member instruction in `min_r..anchor` may be
    // transitively reachable from `members` AND feed `ext_inputs`.
    let min_store = store_seeds
        .iter()
        .flat_map(|s| s.stores)
        .min()
        .unwrap_or(anchor);
    let mut tainted: Vec<IrRef> = Vec::new();
    for raw in min_r.0..anchor.0 {
        let r = IrRef(raw);
        if is_member(r) {
            continue;
        }
        let ins = ir.ins(r);
        let op = ins.op();
        if op == IrOp::NOP {
            continue;
        }
        // For store packets, forbid any other store in [min_r..anchor] and any other load
        // after the first store (reads before the first store do not conflict with loads).
        if !store_seeds.is_empty()
            && (op.is_memory_store()
                || op.info().side_effect()
                || (r >= min_store
                    && matches!(op, IrOp::XLOAD | IrOp::ALOAD | IrOp::ILOAD | IrOp::FLOAD)))
        {
            return Err(Reject::Dependence);
        }
        let info = op.info();
        let reads_member = |arg: IrRef| is_member(arg) || tainted.binary_search(&arg).is_ok();
        if (info.op1 == Operand::Ref && reads_member(ins.ref1()))
            || (info.op2 == Operand::Ref && reads_member(ins.ref2()))
        {
            tainted.push(r);
        }
    }
    for &inp in &ext_inputs {
        if tainted.binary_search(&inp).is_ok() {
            return Err(Reject::Dependence);
        }
    }

    // 3. Check external uses of all members across the whole trace & all guard-reachable snapshots.
    for r in ir.inst_refs() {
        if is_member(r) {
            continue;
        }
        let ins = ir.ins(r);
        let info = ins.op().info();
        for (mode, arg) in [(info.op1, ins.ref1()), (info.op2, ins.ref2())] {
            if mode == Operand::Ref && is_member(arg) {
                if !is_scalar_out(arg) || r <= anchor {
                    return Err(Reject::Dependence);
                }
            }
        }
    }
    for (sid, snap) in ir.snaps().iter().enumerate() {
        if !exiting[sid] {
            continue;
        }
        for (_, entry) in crate::ir::snap::records(ir.snap_entries(sid as u32)) {
            let v = entry.value();
            if is_member(v) {
                if !is_scalar_out(v) || snap.ins <= anchor {
                    return Err(Reject::Snapshot);
                }
            }
            if entry.is_store() && is_member(entry.store_object()) {
                return Err(Reject::Snapshot);
            }
        }
    }

    // 4. For store packets: require all LoadContig loads to precede all StoreOut stores in
    // original IR order, verify preheader safety for all views, and classify aliasing.
    if !store_seeds.is_empty() {
        let min_store = store_seeds
            .iter()
            .flat_map(|s| s.stores)
            .min()
            .unwrap();
        // Ensure no member XLOAD appears after min_store.
        for &m in &members {
            if ir.op(m) == IrOp::XLOAD && m > min_store {
                return Err(Reject::Dependence);
            }
        }
        // Check preheader safety for every view in LoadContig and StoreOut.
        let mut earliest = lp;
        let mut write_firsts = [IrRef(0); MAX_SLP_STORE_OUTPUTS];
        for (i, s) in store_seeds.iter().enumerate() {
            let (_, e) = check_view_graph(ir, lp, IrRef(0), s.addr0.first)?;
            earliest = earliest.min(e);
            write_firsts[i] = s.addr0.first;
        }
        for a in grower.load_addrs[..grower.node_count].iter().flatten() {
            let (_, e) = check_view_graph(ir, lp, IrRef(0), a.first)?;
            earliest = earliest.min(e);
        }
        check_slp_preheader(ir, earliest, lp, &write_firsts[..store_seeds.len()])?;
    }

    // Ensure distinct external inputs fit in `SlpPacket::extra_uses`'s 48-entry table.
    ext_inputs.sort_unstable();
    ext_inputs.dedup();
    if ext_inputs.len() > 48 {
        return Err(Reject::Shape);
    }

    // 5. Build final nodes & outputs with exact aliasing flags.
    let mut nodes = grower.nodes;
    let mut need_w_disjoint = [false; 3];
    const W_PAIRS: [(usize, usize); 3] = [(0, 1), (0, 2), (1, 2)];
    for (pi, &(i, j)) in W_PAIRS.iter().enumerate() {
        if j >= store_seeds.len() {
            continue;
        }
        let a0 = store_seeds[i].addr0;
        let a1 = store_seeds[j].addr0;
        let mut static_disjoint = spans_apart_structural(ir, a0.view, a1.view, lp);
        if a0.key() == a1.key() {
            let Some(diff) = a0.const_off.checked_sub(a1.const_off).and_then(i64::checked_abs) else {
                return Err(Reject::Dependence);
            };
            if diff < 4 {
                return Err(Reject::Dependence);
            }
            static_disjoint = true;
        }
        need_w_disjoint[pi] = !static_disjoint;
    }

    for ni in 0..grower.node_count {
        if let SlpNode::LoadContig {
            ref mut span_check, ..
        } = nodes[ni]
        {
            let ra = grower.load_addrs[ni].ok_or(Reject::View)?;
            // If this read matches ANOTHER write output `wj != oi` (e.g. pv read vs mv write),
            // the W_i-vs-W_j disjointness proof/check already guarantees it does not overlap W_oi.
            let matches_other_write = |oi: usize| -> bool {
                store_seeds.iter().enumerate().any(|(wj, other)| {
                    wj != oi && ra.key() == other.addr0.key() && ra.const_off == other.addr0.const_off
                })
            };
            for (oi, ws) in store_seeds.iter().enumerate() {
                let wa = ws.addr0;
                if ra.key() == wa.key() {
                    let Some(diff) = ra.const_off.checked_sub(wa.const_off).and_then(i64::checked_abs) else {
                        return Err(Reject::Dependence);
                    };
                    if diff == 0 || diff >= 4 {
                        // Identical mapping (reads precede writes) or statically disjoint.
                        span_check[oi] = false;
                    } else {
                        // Statically known partial overlap (1, 2, or 3 elements)!
                        return Err(Reject::Dependence);
                    }
                } else if matches_other_write(oi) || spans_apart_structural(ir, ra.view, wa.view, lp) {
                    span_check[oi] = false;
                } else {
                    span_check[oi] = true;
                }
            }
        }
    }

    let mut outputs = [SlpOutput::Scalar {
        refs: [IrRef(0); 4],
        ext: [ScalarExt::Signed; 4],
        root: 0,
    }; MAX_SLP_OUTPUTS];
    let mut output_count = 0_usize;
    let mut raw_sched: Vec<(IrRef, u8, u8)> = Vec::with_capacity(store_seeds.len() * 4);
    for (i, s) in store_seeds.iter().enumerate() {
        outputs[output_count] = SlpOutput::Store {
            view: s.addr0.view,
            first: s.addr0.first,
            ptr0: s.ptr0,
            root: root_nodes[i],
        };
        for lane in 0..4_u8 {
            raw_sched.push((s.stores[usize::from(lane)], output_count as u8, lane));
        }
        output_count += 1;
    }
    raw_sched.sort_by_key(|&(r, _, _)| r);
    let mut store_schedule = [(0_u8, 0_u8); 4 * MAX_SLP_STORE_OUTPUTS];
    for (idx, &(_, oi, lane)) in raw_sched.iter().enumerate() {
        store_schedule[idx] = (oi, lane);
    }
    let store_schedule_len = raw_sched.len() as u8;

    let store_n = store_seeds.len();
    for (i, s) in scalar_seeds.iter().enumerate() {
        outputs[output_count] = SlpOutput::Scalar {
            refs: s.refs,
            ext: s.ext,
            root: root_nodes[store_n + i],
        };
        output_count += 1;
    }
    let output_count = output_count as u8;

    let mut suppressed = [IrRef(0); MAX_SLP_MEMBERS];
    let mut suppressed_count = 0_usize;
    for &m in &members {
        if m != anchor {
            if suppressed_count >= MAX_SLP_MEMBERS {
                return Err(Reject::Shape);
            }
            suppressed[suppressed_count] = m;
            suppressed_count += 1;
        }
    }
    let mut scalar_out_suppressed = [IrRef(0); 8];
    let mut scalar_out_suppressed_count = 0_usize;
    for &r in &scalar_out_refs[..scalar_out_count] {
        if r != anchor {
            scalar_out_suppressed[scalar_out_suppressed_count] = r;
            scalar_out_suppressed_count += 1;
        }
    }

    let alu_ops = (grower.alu_scalars / 4) as u8;
    Ok(SlpPacket {
        anchor,
        nodes,
        node_count: grower.node_count as u8,
        outputs,
        output_count,
        suppressed,
        suppressed_count: suppressed_count as u8,
        scalar_out_suppressed,
        scalar_out_suppressed_count: scalar_out_suppressed_count as u8,
        store_schedule,
        store_schedule_len,
        need_w_disjoint,
        alu_ops,
        emitted: false,
        declined: false,
    })
}

/// Preheader check for SLP views: forbid calls, GC points, barriers, atomics, or stores
/// other than 32-bit element stores into matched write views between `earliest` and `lp`.
fn check_slp_preheader(
    ir: &IrBuf,
    earliest: IrRef,
    lp: IrRef,
    write_firsts: &[IrRef],
) -> Result<(), Reject> {
    for raw in earliest.0..lp.0 {
        let r = IrRef(raw);
        let ins = ir.ins(r);
        let op = ins.op();
        if ir.sink_tags && matches!(ins.r(), RID_SINK | RID_SUNK) {
            return Err(Reject::Shape);
        }
        match op {
            IrOp::NOP | IrOp::USE => {}
            IrOp::XSTORE => {
                if ins.t.is_guard() || !matches!(ir.ty(ins.ref2()).base(), IrType::I32 | IrType::U32)
                {
                    return Err(Reject::Dependence);
                }
                let p = ins.ref1();
                let ok = normalize_w32_addr(ir, lp, p)
                    .is_some_and(|a| write_firsts.contains(&a.first));
                if !ok {
                    return Err(Reject::Dependence);
                }
            }
            IrOp::XLOAD => {
                if ins.op2 & XLOAD_ATOMIC != 0 {
                    return Err(Reject::Dependence);
                }
            }
            op if op.is_call_point()
                || op.is_atomic()
                || op.is_memory_store()
                || op.info().side_effect()
                || matches!(
                    op,
                    IrOp::OBAR
                        | IrOp::ABAR
                        | IrOp::PROF
                        | IrOp::POLL
                        | IrOp::RENAME
                        | IrOp::LOOP
                        | IrOp::PHI
                ) =>
            {
                return Err(Reject::Dependence);
            }
            _ => {}
        }
    }
    Ok(())
}

/// Prices an SLP packet honestly against the scalar instructions it replaces.
/// Requires saving at least 4 instructions AND at least 20%.
fn cost_packet(packet: &SlpPacket, target: VectorTarget) -> Result<(), Reject> {
    let mut scalar_insns = 0_u32;
    let mut vec_insns = 0_u32;

    let mut distinct_views: Vec<IrRef> = Vec::new();
    let mut distinct_streams: Vec<(IrRef, IrRef)> = Vec::new();
    let mut span_checks = 0_u32;
    let x64 = target != VectorTarget::Neon;
    let schedule = if x64 {
        Some(super::schedule::schedule_slp_dag(packet).ok_or(Reject::Pressure)?)
    } else {
        None
    };

    for (i, node) in packet.nodes[..usize::from(packet.node_count)].iter().enumerate() {
        if let Some(s) = &schedule {
            let reg = |a: u8| s.slot[usize::from(a)];
            let dst = s.slot[i];
            // Scalar x64 shifts and bitwise ALU operations are destructive
            // too. When both sources survive, each scalar lane needs its own
            // copy. Do not charge adds (LEA) or subtracts with an immediate.
            match *node {
                SlpNode::Bin { op: VecBinOp::Band | VecBinOp::Bor | VecBinOp::Bxor, a, b }
                    if dst != reg(a) && dst != reg(b) => scalar_insns += 4,
                SlpNode::ShiftImm { a, .. } | SlpNode::Un { a, .. }
                    if dst != reg(a) => scalar_insns += 4,
                _ => {}
            }
            vec_insns += match *node {
                SlpNode::Bin { op, a, b } => op.copies(dst, reg(a), reg(b), target)?,
                SlpNode::Un { op, a } => 1 + u32::from(op == VecUnOp::Neg && dst == reg(a)),
                SlpNode::ShiftImm { a, .. } => u32::from(dst != reg(a)),
                SlpNode::Pack(_) if target == VectorTarget::Sse2 => 6,
                SlpNode::Splat(_) => 1,
                _ => 0,
            };
        }
        match *node {
            SlpNode::LoadContig {
                view,
                ptr0,
                span_check,
                ..
            } => {
                scalar_insns += 4;
                vec_insns += 1;
                if !distinct_views.contains(&view) {
                    distinct_views.push(view);
                }
                if !distinct_streams.contains(&(view, ptr0)) {
                    distinct_streams.push((view, ptr0));
                }
                for need in span_check {
                    if need {
                        span_checks += 1;
                    }
                }
            }
            SlpNode::Pack(_) => {
                vec_insns += 4;
            }
            SlpNode::Splat(_) => {
                vec_insns += 1;
            }
            SlpNode::Un { .. } | SlpNode::Bin { .. } | SlpNode::ShiftImm { .. } => {
                scalar_insns += 4;
                vec_insns += 1;
            }
        }
    }

    for out in &packet.outputs[..usize::from(packet.output_count)] {
        match *out {
            SlpOutput::Store { view, ptr0, .. } => {
                scalar_insns += 4;
                vec_insns += 1;
                if !distinct_views.contains(&view) {
                    distinct_views.push(view);
                }
                if !distinct_streams.contains(&(view, ptr0)) {
                    distinct_streams.push((view, ptr0));
                }
            }
            SlpOutput::Scalar { .. } => {
                // Cross-domain lane extracts plus loop-carried repacking.
                vec_insns += 12;
            }
        }
    }

    if packet.has_memory() {
        // x64 folds AREF and constant offsets, but not a word address
        // ADD.ptr(first, BSHL(index, 2)). Only lane zero's pointer survives
        // packing; count one saved address op per other lane, once per
        // stream even when the load and store share all four addresses.
        if x64 {
            scalar_insns += 3 * distinct_streams.len() as u32;
        }
        // Grouped per-view privacy and (len - 4), per-stream bounds,
        // disjointness and the jump around the scalar memory fallback.
        vec_insns += 14 * distinct_views.len() as u32;
        vec_insns += (if x64 { 5 } else { 4 }) * distinct_streams.len() as u32;
        vec_insns += (if x64 { 6 } else { 5 }) * span_checks;
        for &need in &packet.need_w_disjoint {
            if need {
                vec_insns += if x64 { 5 } else { 4 };
            }
        }
        vec_insns += 1;
    }

    if scalar_insns <= vec_insns {
        return Err(Reject::Cost);
    }
    let saved = scalar_insns - vec_insns;
    if saved < 4 || saved * 5 < scalar_insns {
        return Err(Reject::Cost);
    }
    Ok(())
}

/// Attempts to build a bounded SLP plan for a loop trace `ir` with `LOOP` at `lp`.
pub(crate) fn plan_slp(ir: &IrBuf, lp: IrRef, target: VectorTarget) -> Result<SlpPlan, Reject> {
    if ir.assembled || lp < IrRef::FIRST || lp >= ir.nins() || ir.op(lp) != IrOp::LOOP {
        return Err(Reject::Shape);
    }
    // Locate terminal POLL and ensure exactly one LOOP and no RENAMEs.
    let mut poll = None;
    for r in ir.inst_refs() {
        let op = ir.op(r);
        if op == IrOp::RENAME || (op == IrOp::LOOP && r != lp) {
            return Err(Reject::Shape);
        }
        if r > lp && op == IrOp::POLL {
            if poll.is_some() {
                return Err(Reject::Shape);
            }
            poll = Some(r);
        }
    }
    let poll = poll.ok_or(Reject::Shape)?;
    let regions = find_guard_free_regions(ir, lp, poll);
    if regions.is_empty() {
        return Err(Reject::Shape);
    }

    let demand = WordDemand::compute(ir, lp);
    let exiting = exiting_snaps(ir);
    let mut packets = Vec::new();
    let mut last_reject = Reject::Shape;

    for region in regions {
        if packets.len() >= MAX_SLP_PACKETS {
            break;
        }
        let non_nop = (region.start.0..=region.end.0)
            .filter(|&raw| ir.op(IrRef(raw)) != IrOp::NOP)
            .count();
        if non_nop > MAX_REGION_INS {
            continue;
        }

        let store_seeds = seed_stores(ir, lp, region);
        let scalar_seeds = seed_phis(ir, lp, poll, region, &exiting, &demand);

        let try_bundle = |s_seeds: &[StoreSeed],
                          p_seeds: &[ScalarSeed],
                          last_reject: &mut Reject|
         -> Option<SlpPacket> {
            let modes: &[LoadMode] = if s_seeds.is_empty() {
                &[LoadMode::None]
            } else {
                &[LoadMode::All, LoadMode::WriteViewsOnly]
            };
            for &load_mode in modes {
                let mut grower = Grower::new(ir, lp, region, &demand, load_mode, s_seeds);
                let mut roots = Vec::with_capacity(s_seeds.len() + p_seeds.len());
                let mut ok = true;
                for s in s_seeds {
                    match grower.grow(s.vals) {
                        Ok(id) => roots.push(id),
                        Err(e) => {
                            *last_reject = e;
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    for s in p_seeds {
                        match grower.grow(s.refs) {
                            Ok(id)
                                if !matches!(
                                    grower.nodes[usize::from(id)],
                                    SlpNode::Pack(_) | SlpNode::Splat(_)
                                ) && s.refs.iter().all(|r| grower.members.contains(r)) =>
                            {
                                roots.push(id)
                            }
                            Ok(_) => {
                                *last_reject = Reject::Shape;
                                ok = false;
                                break;
                            }
                            Err(e) => {
                                *last_reject = e;
                                ok = false;
                                break;
                            }
                        }
                    }
                }
                if !ok {
                    continue;
                }
                match schedule(ir, lp, region, &exiting, &grower, s_seeds, p_seeds, &roots) {
                    Ok(pkt) => match cost_packet(&pkt, target) {
                        Ok(()) => return Some(pkt),
                        Err(e) => *last_reject = e,
                    },
                    Err(e) => *last_reject = e,
                }
            }
            None
        };

        // Strategy 0: combined StoreOut + ScalarOut when both coexist (e.g. carried pv/mv + hc store).
        if !store_seeds.is_empty()
            && !scalar_seeds.is_empty()
            && store_seeds.len() + scalar_seeds.len() <= MAX_SLP_OUTPUTS
            && let Some(pkt) = try_bundle(&store_seeds, &scalar_seeds, &mut last_reject)
        {
            packets.push(pkt);
            continue;
        }
        // Strategy 1: contiguous 4-lane StoreOut seeds only.
        if !store_seeds.is_empty()
            && let Some(pkt) = try_bundle(&store_seeds, &[], &mut last_reject)
        {
            packets.push(pkt);
            continue;
        }
        // Strategy 2: pure-arithmetic 4-lane ScalarOut PHI seeds (zero memory checks!).
        if !scalar_seeds.is_empty()
            && let Some(pkt) = try_bundle(&[], &scalar_seeds, &mut last_reject)
        {
            packets.push(pkt);
            continue;
        }
    }

    if packets.is_empty() {
        return Err(last_reject);
    }
    packets.sort_by_key(|p| p.anchor);
    Ok(SlpPlan { packets })
}

#[cfg(test)]
mod tests {
    use isa::arm64::decode;

    use super::{MAX_SLP_OUTPUTS, SlpPlan, VectorTarget};
    use crate::asm::arm64::Arm64;
    use crate::asm::{Input, VectorStatus, assemble};
    use crate::ir::parse::parse;
    use crate::ir::snap::SnapEntry;
    use crate::ir::{IrBuf, IrOp, IrRef};
    use crate::opt::vector::Reject;

    fn plan_slp(ir: &IrBuf, lp: IrRef) -> Result<SlpPlan, Reject> {
        super::plan_slp(ir, lp, VectorTarget::Neon)
    }

    fn find_loop(buf: &IrBuf) -> IrRef {
        buf.inst_refs()
            .find(|&r| buf.op(r) == IrOp::LOOP)
            .expect("LOOP")
    }

    /// Builds a 4-lane Myers-like 2-output contiguous-store IR over one shared SoA view
    /// (`state[0..3]` = pv, `state[4..7]` = mv) with configurable store lane permutation,
    /// commutative swap on lane 1, and optional guard insertion between stores.
    fn build_soa_2out(store_perm: [usize; 4], swap_lane1_comm: bool, mid_guard: bool) -> String {
        let mut out = String::new();
        out.push_str("trace 1 start 4\n");
        out.push_str("k K001 none KPRI\n");
        out.push_str("k K002 false KPRI\n");
        out.push_str("k K003 true KPRI\n");
        out.push_str("k K004 i64 KI64 1\n");
        out.push_str("k K006 i64 KI64 2\n");
        out.push_str("k K008 i64 KI64 3\n");
        out.push_str("k K010 i64 KI64 4\n");
        out.push_str("k K012 i64 KI64 5\n");
        out.push_str("k K014 i64 KI64 6\n");
        out.push_str("k K016 i64 KI64 7\n");
        out.push_str("0000 ptr BASE #0 #0\n");
        out.push_str("0001 ptr TH\n");
        out.push_str("snap 0 ins 0002 pc 4 top 5 depth 0 flags 0 count 0 mcofs 0 [ ]\n");
        out.push_str("0002 > obj SLOAD #0 #0x21\n"); // state view (pv at off+0..3, mv at off+4..7)
        out.push_str("0003 > int SLOAD #1 #0x21\n"); // limit
        out.push_str("0004 i64 CONV 0003 int.i64\n");
        out.push_str("0005 > int SLOAD #2 #0x21\n"); // off
        out.push_str("0006 + i64 CONV 0005 int.i64\n");
        out.push_str("0007 > int SLOAD #3 #0x21\n"); // k
        out.push_str("0008 i64 CONV 0007 int.i64\n");
        out.push_str("0009 ptr FLOAD 0002 jsta.cell\n");
        out.push_str("0010 i64 FLOAD 0002 jsta.byte_offset\n");
        out.push_str("0011 ptr FLOAD 0009 backing.data\n");
        out.push_str("0012 ptr ADD 0011 0010\n");
        out.push_str("snap 1 ins 0013 pc 4 top 5 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]\n");
        out.push_str("0013 > nil LOOP\n");

        let mut next = 14_u32;
        let off_ks = ["", "K004", "K006", "K008", "K010", "K012", "K014", "K016"];
        let mut pv_ptr = [0_u32; 4];
        let mut mv_ptr = [0_u32; 4];
        let mut pv_in = [0_u32; 4];
        let mut mv_in = [0_u32; 4];

        for l in 0..4 {
            let idx = if l == 0 {
                6
            } else {
                let r = next;
                out.push_str(&format!("{r:04} i64 ADD 0006 {}\n", off_ks[l]));
                next += 1;
                r
            };
            let sh = next;
            out.push_str(&format!("{sh:04} i64 BSHL {idx:04} K006\n"));
            next += 1;
            let p = next;
            out.push_str(&format!("{p:04} ptr ADD 0012 {sh:04}\n"));
            next += 1;
            pv_ptr[l] = p;
            let ld = next;
            out.push_str(&format!("{ld:04} i32 XLOAD {p:04} #0x2\n"));
            next += 1;
            let cv = next;
            out.push_str(&format!("{cv:04} i64 CONV {ld:04} i32.i64\n"));
            next += 1;
            pv_in[l] = cv;
        }
        for l in 0..4 {
            let idx = next;
            out.push_str(&format!("{idx:04} i64 ADD 0006 {}\n", off_ks[4 + l]));
            next += 1;
            let sh = next;
            out.push_str(&format!("{sh:04} i64 BSHL {idx:04} K006\n"));
            next += 1;
            let p = next;
            out.push_str(&format!("{p:04} ptr ADD 0012 {sh:04}\n"));
            next += 1;
            mv_ptr[l] = p;
            let ld = next;
            out.push_str(&format!("{ld:04} i32 XLOAD {p:04} #0x2\n"));
            next += 1;
            let cv = next;
            out.push_str(&format!("{cv:04} i64 CONV {ld:04} i32.i64\n"));
            next += 1;
            mv_in[l] = cv;
        }

        let mut pv_out = [0_u32; 4];
        let mut mv_out = [0_u32; 4];
        for l in 0..4 {
            let p = pv_in[l];
            let m = mv_in[l];
            // 10-op independent Myers-like DAG per lane, with optional swapped commutative op on lane 1.
            let t1 = next;
            if swap_lane1_comm && l == 1 {
                out.push_str(&format!("{t1:04} i64 BAND 0008 {p:04}\n"));
            } else {
                out.push_str(&format!("{t1:04} i64 BAND {p:04} 0008\n"));
            }
            next += 1;
            let t2 = next;
            out.push_str(&format!("{t2:04} i64 ADD {t1:04} {p:04}\n"));
            next += 1;
            let t3 = next;
            out.push_str(&format!("{t3:04} i64 BXOR {t2:04} {p:04}\n"));
            next += 1;
            let t4 = next;
            out.push_str(&format!("{t4:04} i64 BOR {t3:04} {m:04}\n"));
            next += 1;
            let t5 = next;
            out.push_str(&format!("{t5:04} i64 BNOT {t4:04}\n"));
            next += 1;
            let t6 = next;
            out.push_str(&format!("{t6:04} i64 BSHL {t5:04} K004\n"));
            next += 1;
            let t7 = next;
            out.push_str(&format!("{t7:04} i64 BOR {t6:04} K004\n"));
            next += 1;
            let t8 = next;
            out.push_str(&format!("{t8:04} i64 BAND {t7:04} {t4:04}\n"));
            next += 1;
            let cv_p = next;
            out.push_str(&format!("{cv_p:04} i32 CONV {t7:04} i64.i32\n"));
            next += 1;
            let cv_m = next;
            out.push_str(&format!("{cv_m:04} i32 CONV {t8:04} i64.i32\n"));
            next += 1;
            pv_out[l] = cv_p;
            mv_out[l] = cv_m;
        }

        for (step_idx, &l) in store_perm.iter().enumerate() {
            if mid_guard && step_idx == 2 {
                out.push_str(&format!(
                    "snap 2 ins {next:04} pc 10 top 5 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]\n"
                ));
                out.push_str(&format!("{next:04} > nil LT 0006 0004\n"));
                next += 1;
            }
            out.push_str(&format!("{next:04} nil XSTORE {:04} {:04}\n", pv_ptr[l], pv_out[l]));
            next += 1;
        }
        for &l in &store_perm {
            out.push_str(&format!("{next:04} nil XSTORE {:04} {:04}\n", mv_ptr[l], mv_out[l]));
            next += 1;
        }

        let adv = next;
        out.push_str(&format!("{adv:04} + i64 ADD 0006 K010\n"));
        next += 1;
        let snap_lt = if mid_guard { 3 } else { 2 };
        out.push_str(&format!(
            "snap {snap_lt} ins {next:04} pc 16 top 5 depth 0 flags 16 count 0 mcofs 0 [ 2:{adv:04} ]\n"
        ));
        out.push_str(&format!("{next:04} > nil LT {adv:04} 0004\n"));
        next += 1;
        out.push_str(&format!(
            "snap {} ins {next:04} pc 4 top 5 depth 0 flags 0 count 0 mcofs 0 [ 2:{adv:04} ]\n",
            snap_lt + 1
        ));
        out.push_str(&format!("{next:04} > nil POLL\n"));
        next += 1;
        out.push_str(&format!("{next:04} i64 PHI 0006 {adv:04}\n"));
        out
    }

    #[test]
    fn slp_accepts_all_24_lane_permutations_repeat_operands_and_assembles_cleanly() {
        // Test all 24 permutations of [0, 1, 2, 3] with commutative swaps and repeat operands
        // (`pv` used 3x across BAND/ADD/BXOR and `t4` reused by both pv and mv outputs).
        let mut perms = Vec::with_capacity(24);
        for a in 0..4 {
            for b in 0..4 {
                if b == a { continue; }
                for c in 0..4 {
                    if c == a || c == b { continue; }
                    let d = 6 - a - b - c;
                    perms.push([a, b, c, d]);
                }
            }
        }
        assert_eq!(perms.len(), 24);
        for (idx, perm) in perms.into_iter().enumerate() {
            let swap = idx % 2 == 1;
            let text = build_soa_2out(perm, swap, false);
            let mut ir = parse(&text).unwrap_or_else(|e| panic!("parse: {e}\n{text}"));
            let lp = find_loop(&ir);
            let plan = plan_slp(&ir, lp).unwrap_or_else(|e| panic!("plan_slp {perm:?}: {e:?}"));
            assert_eq!(plan.packets.len(), 1);
            let pkt = &plan.packets[0];
            assert_eq!(pkt.output_count, 2);
            assert_eq!(pkt.need_w_disjoint, [false; 3], "same view +0 vs +4 is statically disjoint");
            assert_eq!(pkt.store_schedule_len, 8);
            let expected: Vec<(u8, u8)> = (0..2_u8)
                .flat_map(|o| perm.into_iter().map(move |l| (o, l as u8)))
                .collect();
            assert_eq!(&pkt.store_schedule[..8], expected.as_slice());

            let mut buf = vec![0_u8; 1 << 14];
            let origin = buf.as_ptr() as u64;
            let input = || Input {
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
            // Exercise the SSE2-only fallback lane operations even on a
            // machine whose CPUID would enable direct inserts/extracts.
            let be = crate::asm::x64::X64::new(
                &mut buf, origin, 1, origin, isa::x64::CpuFeatures::BASELINE,
            );
            let (assembled, _) = assemble(&mut ir.clone(), be, input()).unwrap();
            let marks = assembled.marks.unwrap();
            assert!(matches!(marks.vector, Some((_, VectorStatus::SlpEmitted {
                packets: 1, outputs: 2, ..
            }))), "{:?}", marks.vector);
            let mut pos = assembled.start;
            let (mut load, mut store, mut packed) = (false, false, false);
            while pos < marks.tail {
                let dec = isa::x64::decode(&buf[pos..marks.tail], origin + pos as u64);
                assert!(!dec.text.starts_with(".byte"), "undecoded byte at {pos}");
                assert!(!dec.text.starts_with("pinsrd") && !dec.text.starts_with("pextrd"));
                load |= dec.text.starts_with("movdqu xmm") && dec.text.contains(", xmmword ptr");
                store |= dec.text.starts_with("movdqu xmmword ptr");
                packed |= dec.text.starts_with("paddd ");
                pos += dec.len;
            }
            assert!(load && store && packed);

            let be = Arm64::new(&mut buf, origin, 1, origin, isa::arm64::CpuFeatures::BASELINE);
            let (assembled, _) = assemble(&mut ir, be, input()).expect("assembles");
            let marks = assembled.marks.expect("marks");
            let (_, status) = marks.vector.expect("vector status");
            assert!(matches!(status, VectorStatus::SlpEmitted { packets: 1, outputs: 2, .. }));
            let mut saw_ldrq = false;
            let mut saw_strq = false;
            let mut saw_vec = false;
            let mut pos = assembled.start;
            while pos < marks.tail {
                let word = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
                let dec = decode(word, origin + pos as u64);
                assert!(!dec.text.contains(".word"), "undecoded word at {pos}: {}", dec.text);
                if dec.text.starts_with("ldr q") { saw_ldrq = true; }
                if dec.text.starts_with("str q") { saw_strq = true; }
                if dec.text.contains(".4s") || dec.text.contains(".16b") { saw_vec = true; }
                pos += 4;
            }
            assert!(saw_ldrq && saw_strq && saw_vec);
            let _ = MAX_SLP_OUTPUTS;
        }
    }

    #[test]
    fn slp_accepts_3out_soa_with_shifts_and_rejects_guard_at_each_position() {
        // 3-output SoA (pv at +0..3, mv at +4..7, hc at +8..11) with right-shift carries.
        let build_3out = |guard_at: Option<usize>| -> String {
            let mut out = String::new();
            out.push_str("trace 1 start 4\n");
            out.push_str("k K001 none KPRI\n");
            out.push_str("k K002 false KPRI\n");
            out.push_str("k K003 true KPRI\n");
            out.push_str("k K004 i64 KI64 1\n");
            out.push_str("k K006 i64 KI64 2\n");
            out.push_str("k K008 i64 KI64 3\n");
            out.push_str("k K010 i64 KI64 4\n");
            out.push_str("k K012 i64 KI64 5\n");
            out.push_str("k K014 i64 KI64 6\n");
            out.push_str("k K016 i64 KI64 7\n");
            out.push_str("k K018 i64 KI64 8\n");
            out.push_str("k K020 i64 KI64 9\n");
            out.push_str("k K022 i64 KI64 10\n");
            out.push_str("k K024 i64 KI64 11\n");
            out.push_str("k K026 i64 KI64 31\n");
            out.push_str("0000 ptr BASE #0 #0\n");
            out.push_str("0001 ptr TH\n");
            out.push_str("snap 0 ins 0002 pc 4 top 5 depth 0 flags 0 count 0 mcofs 0 [ ]\n");
            out.push_str("0002 > obj SLOAD #0 #0x21\n");
            out.push_str("0003 > int SLOAD #1 #0x21\n");
            out.push_str("0004 i64 CONV 0003 int.i64\n");
            out.push_str("0005 > int SLOAD #2 #0x21\n");
            out.push_str("0006 + i64 CONV 0005 int.i64\n");
            out.push_str("0007 > int SLOAD #3 #0x21\n");
            out.push_str("0008 i64 CONV 0007 int.i64\n");
            out.push_str("0009 ptr FLOAD 0002 jsta.cell\n");
            out.push_str("0010 i64 FLOAD 0002 jsta.byte_offset\n");
            out.push_str("0011 ptr FLOAD 0009 backing.data\n");
            out.push_str("0012 ptr ADD 0011 0010\n");
            out.push_str("snap 1 ins 0013 pc 4 top 5 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]\n");
            out.push_str("0013 > nil LOOP\n");

            let mut next = 14_u32;
            let mut snap_id = 2_u32;
            let off_ks = ["", "K004", "K006", "K008", "K010", "K012", "K014", "K016", "K018", "K020", "K022", "K024"];
            let mut pv_ptr = [0_u32; 4];
            let mut mv_ptr = [0_u32; 4];
            let mut hc_ptr = [0_u32; 4];
            let mut pv_in = [0_u32; 4];
            let mut mv_in = [0_u32; 4];

            let emit_guard = |pos: usize, next: &mut u32, snap_id: &mut u32, out: &mut String| {
                if guard_at == Some(pos) {
                    out.push_str(&format!(
                        "snap {snap_id} ins {:04} pc 10 top 5 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]\n",
                        *next
                    ));
                    out.push_str(&format!("{:04} > nil LT 0006 0004\n", *next));
                    *next += 1;
                    *snap_id += 1;
                }
            };

            for l in 0..4 {
                let idx = if l == 0 { 6 } else { let r = next; out.push_str(&format!("{r:04} i64 ADD 0006 {}\n", off_ks[l])); next += 1; r };
                let sh = next; out.push_str(&format!("{sh:04} i64 BSHL {idx:04} K006\n")); next += 1;
                let p = next; out.push_str(&format!("{p:04} ptr ADD 0012 {sh:04}\n")); next += 1;
                pv_ptr[l] = p;
                let ld = next; out.push_str(&format!("{ld:04} i32 XLOAD {p:04} #0x2\n")); next += 1;
                let cv = next; out.push_str(&format!("{cv:04} i64 CONV {ld:04} i32.i64\n")); next += 1;
                pv_in[l] = cv;
            }
            emit_guard(0, &mut next, &mut snap_id, &mut out); // guard between pv loads and mv loads
            for l in 0..4 {
                let idx = next; out.push_str(&format!("{idx:04} i64 ADD 0006 {}\n", off_ks[4 + l])); next += 1;
                let sh = next; out.push_str(&format!("{sh:04} i64 BSHL {idx:04} K006\n")); next += 1;
                let p = next; out.push_str(&format!("{p:04} ptr ADD 0012 {sh:04}\n")); next += 1;
                mv_ptr[l] = p;
                let ld = next; out.push_str(&format!("{ld:04} i32 XLOAD {p:04} #0x2\n")); next += 1;
                let cv = next; out.push_str(&format!("{cv:04} i64 CONV {ld:04} i32.i64\n")); next += 1;
                mv_in[l] = cv;
            }
            for l in 0..4 {
                let idx = next; out.push_str(&format!("{idx:04} i64 ADD 0006 {}\n", off_ks[8 + l])); next += 1;
                let sh = next; out.push_str(&format!("{sh:04} i64 BSHL {idx:04} K006\n")); next += 1;
                let p = next; out.push_str(&format!("{p:04} ptr ADD 0012 {sh:04}\n")); next += 1;
                hc_ptr[l] = p;
            }
            emit_guard(1, &mut next, &mut snap_id, &mut out); // guard between loads and ALU

            let mut pv_out = [0_u32; 4];
            let mut mv_out = [0_u32; 4];
            let mut hc_out = [0_u32; 4];
            for l in 0..4 {
                let p = pv_in[l];
                let m = mv_in[l];
                let t1 = next; out.push_str(&format!("{t1:04} i64 BAND {p:04} 0008\n")); next += 1;
                let t2 = next; out.push_str(&format!("{t2:04} i64 ADD {t1:04} {p:04}\n")); next += 1;
                let t2c = next; out.push_str(&format!("{t2c:04} i32 CONV {t2:04} i64.i32\n")); next += 1;
                let t2w = next; out.push_str(&format!("{t2w:04} i64 CONV {t2c:04} i32.i64\n")); next += 1;
                let t3 = next; out.push_str(&format!("{t3:04} i64 BXOR {t2w:04} {p:04}\n")); next += 1;
                let t4 = next; out.push_str(&format!("{t4:04} i64 BOR {t3:04} {m:04}\n")); next += 1;
                if l == 1 { emit_guard(2, &mut next, &mut snap_id, &mut out); } // guard mid-ALU
                let t5 = next; out.push_str(&format!("{t5:04} i64 BNOT {t4:04}\n")); next += 1;
                let ph = next; out.push_str(&format!("{ph:04} i64 BOR {m:04} {t5:04}\n")); next += 1;
                let mh = next; out.push_str(&format!("{mh:04} i64 BAND {p:04} {t4:04}\n")); next += 1;
                let s1 = next; out.push_str(&format!("{s1:04} i64 BSAR {ph:04} K026\n")); next += 1;
                let b1 = next; out.push_str(&format!("{b1:04} i64 BAND {s1:04} K004\n")); next += 1;
                let s2 = next; out.push_str(&format!("{s2:04} i64 BSAR {mh:04} K026\n")); next += 1;
                let b2 = next; out.push_str(&format!("{b2:04} i64 BAND {s2:04} K006\n")); next += 1;
                let hc = next; out.push_str(&format!("{hc:04} i64 BOR {b1:04} {b2:04}\n")); next += 1;
                let phs = next; out.push_str(&format!("{phs:04} i64 BSHL {ph:04} K004\n")); next += 1;
                let npv = next; out.push_str(&format!("{npv:04} i64 BOR {phs:04} {mh:04}\n")); next += 1;
                let nmv = next; out.push_str(&format!("{nmv:04} i64 BAND {phs:04} {t4:04}\n")); next += 1;
                let cvp = next; out.push_str(&format!("{cvp:04} i32 CONV {npv:04} i64.i32\n")); next += 1;
                let cvm = next; out.push_str(&format!("{cvm:04} i32 CONV {nmv:04} i64.i32\n")); next += 1;
                let cvh = next; out.push_str(&format!("{cvh:04} i32 CONV {hc:04} i64.i32\n")); next += 1;
                pv_out[l] = cvp; mv_out[l] = cvm; hc_out[l] = cvh;
            }

            emit_guard(3, &mut next, &mut snap_id, &mut out); // guard between ALU and stores
            for l in 0..4 {
                if l == 2 { emit_guard(4, &mut next, &mut snap_id, &mut out); } // guard mid-pv stores
                out.push_str(&format!("{next:04} nil XSTORE {:04} {:04}\n", pv_ptr[l], pv_out[l])); next += 1;
            }
            emit_guard(5, &mut next, &mut snap_id, &mut out); // guard between pv and mv stores
            for l in 0..4 {
                out.push_str(&format!("{next:04} nil XSTORE {:04} {:04}\n", mv_ptr[l], mv_out[l])); next += 1;
            }
            for l in 0..4 {
                out.push_str(&format!("{next:04} nil XSTORE {:04} {:04}\n", hc_ptr[l], hc_out[l])); next += 1;
            }

            let adv = next; out.push_str(&format!("{adv:04} + i64 ADD 0006 K010\n")); next += 1;
            out.push_str(&format!("snap {snap_id} ins {next:04} pc 16 top 5 depth 0 flags 16 count 0 mcofs 0 [ 2:{adv:04} ]\n"));
            out.push_str(&format!("{next:04} > nil LT {adv:04} 0004\n")); next += 1;
            snap_id += 1;
            out.push_str(&format!("snap {snap_id} ins {next:04} pc 4 top 5 depth 0 flags 0 count 0 mcofs 0 [ 2:{adv:04} ]\n"));
            out.push_str(&format!("{next:04} > nil POLL\n")); next += 1;
            out.push_str(&format!("{next:04} i64 PHI 0006 {adv:04}\n"));
            out
        };

        // Guard-free 3-output SoA succeeds with 3 outputs and zero runtime disjoint checks.
        let clean = build_3out(None);
        let ir = parse(&clean).expect("clean 3out parses");
        let plan = plan_slp(&ir, find_loop(&ir)).expect("clean 3out accepted");
        assert_eq!(plan.packets.len(), 1);
        assert_eq!(plan.packets[0].output_count, 3);
        assert_eq!(plan.packets[0].need_w_disjoint, [false; 3]);

        // Inserting a guard at positions 0..=5 must never let any SLP packet cross the guard;
        // guards inside ALU or stores (pos 2..=5) prevent the 3-output packet from forming.
        for pos in 0..=5 {
            let guarded = build_3out(Some(pos));
            let ir = parse(&guarded).expect("guarded 3out parses");
            let lp = find_loop(&ir);
            let guard_ref = ir
                .inst_refs()
                .find(|&r| r > lp && ir.op(r) == IrOp::LT)
                .expect("inserted guard LT");
            let res = plan_slp(&ir, lp);
            if let Ok(p) = res {
                for pkt in &p.packets {
                    let all_after = pkt.anchor > guard_ref
                        && pkt.suppressed[..usize::from(pkt.suppressed_count)]
                            .iter()
                            .all(|&m| m > guard_ref);
                    let all_before = pkt.anchor < guard_ref
                        && pkt.suppressed[..usize::from(pkt.suppressed_count)]
                            .iter()
                            .all(|&m| m < guard_ref);
                    assert!(
                        all_after || all_before,
                        "guard at pos {pos}: packet crossed guard {guard_ref:?}"
                    );
                    if pos >= 2 {
                        assert!(
                            pkt.output_count < 3,
                            "guard at pos {pos} must not allow full 3-output packet"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn slp_rejects_mid_region_guard_cyclic_bundle_and_external_side_use() {
        // 1. Guard inserted between stores splits the region so 4 contiguous stores no longer coexist.
        let guarded = build_soa_2out([0, 1, 2, 3], false, true);
        let ir = parse(&guarded).expect("guarded parses");
        assert!(plan_slp(&ir, find_loop(&ir)).is_err());

        // 2. Simultaneous cross-lane dependency cycle (`a0` reads `b1` while `b0` reads `a1`) -> Dependence.
        let cyclic = "\
trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 10 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x21
0003 + i64 CONV 0002 int.i64
0004 > int SLOAD #1 #0x21
0005 i64 CONV 0004 int.i64
0006 > int SLOAD #2 #0x21
0007 + i64 CONV 0006 int.i64
0008 > int SLOAD #3 #0x21
0009 + i64 CONV 0008 int.i64
0010 > int SLOAD #4 #0x21
0011 + i64 CONV 0010 int.i64
0012 > int SLOAD #5 #0x21
0013 + i64 CONV 0012 int.i64
snap 1 ins 0014 pc 4 top 10 depth 0 flags 0 count 0 mcofs 0 [ 0:0003 ]
0014 > nil LOOP
0015 i64 BXOR 0007 K004
0016 i64 BXOR 0009 K004
0017 i64 BXOR 0011 K004
0018 i64 BXOR 0013 K004
0019 i64 ADD 0015 0016
0020 i64 ADD 0016 0017
0021 i64 ADD 0017 0018
0022 i64 ADD 0018 0015
0023 + i64 BXOR 0019 K004
0024 + i64 BXOR 0020 K004
0025 + i64 BXOR 0021 K004
0026 + i64 BXOR 0022 K004
0027 + i64 ADD 0003 K004
snap 2 ins 0028 pc 16 top 10 depth 0 flags 16 count 0 mcofs 0 [ 0:0027 ]
0028 > nil LT 0027 0005
snap 3 ins 0029 pc 4 top 10 depth 0 flags 0 count 0 mcofs 0 [ 0:0027 2:0023 3:0024 4:0025 5:0026 ]
0029 > nil POLL
0030 i64 PHI 0003 0027
0031 i64 PHI 0007 0023
0032 i64 PHI 0009 0024
0033 i64 PHI 0011 0025
0034 i64 PHI 0013 0026
";
        let mut ir = parse(cyclic).expect("cyclic parses");
        let poll_snap = ir.snaps().len() as u32 - 1;
        for entry in ir.snap_entries_mut(poll_snap) {
            if entry.slot() >= 2 {
                *entry = entry.with_flags(SnapEntry::I32);
            }
        }
        // In `cyclic`, `0015..0018` are used twice in rotated order `[0016, 0017, 0018, 0015]` ->
        // `0016..0015` cannot form a second non-overlapping bundle without colliding with `0015..0018`,
        // AND the 3-op packet is unprofitable after packing (`Cost` or `Dependence`).
        let res = plan_slp(&ir, find_loop(&ir));
        assert!(matches!(res, Err(Reject::Cost | Reject::Dependence | Reject::Shape)), "got {res:?}");

        // 3. External scalar side use of an internal node (`0019` exposed in POLL snapshot) -> reject.
        let mut side_use = parse(
            "\
trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 10 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x21
0003 + i64 CONV 0002 int.i64
0004 > int SLOAD #1 #0x21
0005 i64 CONV 0004 int.i64
0006 > int SLOAD #2 #0x21
0007 + i64 CONV 0006 int.i64
0008 > int SLOAD #3 #0x21
0009 + i64 CONV 0008 int.i64
0010 > int SLOAD #4 #0x21
0011 + i64 CONV 0010 int.i64
0012 > int SLOAD #5 #0x21
0013 + i64 CONV 0012 int.i64
snap 1 ins 0014 pc 4 top 10 depth 0 flags 0 count 0 mcofs 0 [ 0:0003 ]
0014 > nil LOOP
0015 i64 BXOR 0007 K004
0016 i64 BXOR 0009 K004
0017 i64 BXOR 0011 K004
0018 i64 BXOR 0013 K004
0019 i64 ADD 0015 0007
0020 i64 ADD 0016 0009
0021 i64 ADD 0017 0011
0022 i64 ADD 0018 0013
0023 i64 BNOT 0019
0024 i64 BNOT 0020
0025 i64 BNOT 0021
0026 i64 BNOT 0022
0027 i64 BSHL 0023 K004
0028 i64 BSHL 0024 K004
0029 i64 BSHL 0025 K004
0030 i64 BSHL 0026 K004
0031 + i64 BXOR 0027 0015
0032 + i64 BXOR 0028 0016
0033 + i64 BXOR 0029 0017
0034 + i64 BXOR 0030 0018
0035 + i64 ADD 0003 K004
snap 2 ins 0036 pc 16 top 10 depth 0 flags 16 count 0 mcofs 0 [ 0:0035 ]
0036 > nil LT 0035 0005
snap 3 ins 0037 pc 4 top 10 depth 0 flags 0 count 0 mcofs 0 [ 0:0035 2:0031 3:0032 4:0033 5:0034 6:0019 ]
0037 > nil POLL
0038 i64 PHI 0003 0035
0039 i64 PHI 0007 0031
0040 i64 PHI 0009 0032
0041 i64 PHI 0011 0033
0042 i64 PHI 0013 0034
",
        )
        .expect("side_use parses");
        let poll_snap = side_use.snaps().len() as u32 - 1;
        for entry in side_use.snap_entries_mut(poll_snap) {
            if entry.slot() >= 2 {
                *entry = entry.with_flags(SnapEntry::I32);
            }
        }
        assert!(matches!(plan_slp(&side_use, find_loop(&side_use)), Err(Reject::Snapshot)));
    }

    #[test]
    fn slp_records_exact_interleaved_cross_output_store_schedule_and_hardening_rejects() {
        // 1. Interleaved 2-output stores: a[0], b[0], b[1], a[1], a[2], b[2], a[3], b[3].
        let mut text = build_soa_2out([0, 1, 2, 3], false, false);
        // Replace the 8 non-interleaved XSTOREs at the end of build_soa_2out with interleaved ones.
        let store_lines: Vec<String> = text
            .lines()
            .filter(|l| l.contains(" XSTORE "))
            .map(String::from)
            .collect();
        assert_eq!(store_lines.len(), 8);
        let interleaved_idx = [0usize, 4, 5, 1, 2, 6, 3, 7];
        let mut new_text = String::new();
        let mut st_seen = 0_usize;
        for line in text.lines() {
            if line.contains(" XSTORE ") {
                let src = &store_lines[interleaved_idx[st_seen]];
                let num = &line[..4];
                let rest = &src[4..];
                new_text.push_str(num);
                new_text.push_str(rest);
                new_text.push('\n');
                st_seen += 1;
            } else {
                new_text.push_str(line);
                new_text.push('\n');
            }
        }
        text = new_text;
        let ir = parse(&text).unwrap_or_else(|e| panic!("parse interleaved: {e}\n{text}"));
        let plan = plan_slp(&ir, find_loop(&ir)).expect("interleaved 2-out accepted");
        assert_eq!(plan.packets.len(), 1);
        let pkt = &plan.packets[0];
        assert_eq!(pkt.store_schedule_len, 8);
        assert_eq!(
            &pkt.store_schedule[..8],
            &[(0, 0), (1, 0), (1, 1), (0, 1), (0, 2), (1, 2), (0, 3), (1, 3)]
        );

        // 2. Transitive >32-bit observer on a PHI-fed ADD must reject phi_low32_ext (no silent truncation).
        let transitive_leak = "\
trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 10 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x21
0003 + i64 CONV 0002 int.i64
0004 > int SLOAD #1 #0x21
0005 i64 CONV 0004 int.i64
0006 > int SLOAD #2 #0x21
0007 + i64 CONV 0006 int.i64
0008 > int SLOAD #3 #0x21
0009 + i64 CONV 0008 int.i64
0010 > int SLOAD #4 #0x21
0011 + i64 CONV 0010 int.i64
0012 > int SLOAD #5 #0x21
0013 + i64 CONV 0012 int.i64
snap 1 ins 0014 pc 4 top 10 depth 0 flags 0 count 0 mcofs 0 [ 0:0003 ]
0014 > nil LOOP
0015 i64 BXOR 0007 K004
0016 i64 BXOR 0009 K004
0017 i64 BXOR 0011 K004
0018 i64 BXOR 0013 K004
0019 + i64 ADD 0015 0007
0020 + i64 ADD 0016 0009
0021 + i64 ADD 0017 0011
0022 + i64 ADD 0018 0013
0023 i64 ADD 0019 K004
0024 + i64 ADD 0003 K004
snap 2 ins 0025 pc 16 top 10 depth 0 flags 16 count 0 mcofs 0 [ 0:0024 7:0023 ]
0025 > nil LT 0024 0005
snap 3 ins 0026 pc 4 top 10 depth 0 flags 0 count 0 mcofs 0 [ 0:0024 2:0019 3:0020 4:0021 5:0022 ]
0026 > nil POLL
0027 i64 PHI 0003 0024
0028 i64 PHI 0007 0019
0029 i64 PHI 0009 0020
0030 i64 PHI 0011 0021
0031 i64 PHI 0013 0022
";
        let mut ir_leak = parse(transitive_leak).expect("transitive_leak parses");
        let poll_snap = ir_leak.snaps().len() as u32 - 1;
        for entry in ir_leak.snap_entries_mut(poll_snap) {
            if entry.slot() >= 2 && entry.slot() <= 5 {
                *entry = entry.with_flags(SnapEntry::I32);
            }
        }
        // Snapshot 2 observes `0023 = ADD(0019, 1)` WITHOUT `SnapEntry::I32` -> must reject.
        assert!(plan_slp(&ir_leak, find_loop(&ir_leak)).is_err());

        // 3. Extreme KI64 offset near i64::MAX must not panic in checked const_off arithmetic.
        let extreme_ki64 = "\
trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 9223372036854775806
k K006 i64 KI64 2
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 5 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x21
0003 > int SLOAD #1 #0x21
0004 i64 CONV 0003 int.i64
0005 > int SLOAD #2 #0x21
0006 + i64 CONV 0005 int.i64
0007 ptr FLOAD 0002 jsta.cell
0008 i64 FLOAD 0002 jsta.byte_offset
0009 ptr FLOAD 0007 backing.data
0010 ptr ADD 0009 0008
snap 1 ins 0011 pc 4 top 5 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]
0011 > nil LOOP
0012 i64 ADD 0006 K004
0013 i64 ADD 0012 K006
0014 i64 BSHL 0013 K006
0015 ptr ADD 0010 0014
0016 i32 XLOAD 0015 #0x2
0017 nil XSTORE 0015 0016
0018 + i64 ADD 0006 K006
snap 2 ins 0019 pc 16 top 5 depth 0 flags 16 count 0 mcofs 0 [ 2:0018 ]
0019 > nil LT 0018 0004
snap 3 ins 0020 pc 4 top 5 depth 0 flags 0 count 0 mcofs 0 [ 2:0018 ]
0020 > nil POLL
0021 i64 PHI 0006 0018
";
        let ir_ext = parse(extreme_ki64).expect("extreme_ki64 parses");
        assert!(plan_slp(&ir_ext, find_loop(&ir_ext)).is_err());
    }
}
