//! Read-only late planner for counted typed-array maps on AArch64 and x86-64.
//!
//! Runs at [`crate::asm::assemble`] on the final scalar IR (before register fields are
//! written), matching up to two read streams and one write stream over private same-width
//! `Float64Array` (`f64x2x2`, VF=2 IC=2) or `Int32Array`/`Uint32Array` (`w32x4`, VF=4 IC=1)
//! views, one raw `i64` induction variable, identical per-lane expression DAGs over strip
//! size `S in {1, 2, 4}`, complete pre-test or post-test loop bounds, and clean `POLL` /
//! terminal snapshots. No IR mutation occurs; rejection leaves the scalar trace untouched.

use crate::ir::ops::{XLOAD_ATOMIC, conv_dst, conv_src};
use crate::ir::snap::{SNAP_BRANCH, SnapEntry};
use crate::ir::{Field, IrBuf, IrOp, IrRef, IrType, Operand, RID_SINK, RID_SUNK};
use crate::opt::narrow::WordDemand;

pub(crate) mod schedule;
pub(crate) mod slp;

/// Target of the assembler, not necessarily the host running it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VectorTarget {
    /// AArch64 Advanced SIMD.
    Neon,
    /// Baseline x86-64.
    Sse2,
    /// x86-64 with packed low-word multiply and direct lane inserts.
    Sse41,
}

/// Maximum non-`NOP` instructions scanned in a loop body.
const MAX_BODY_INS: usize = 160;
/// Maximum snapshot map entries examined across body snapshots.
const MAX_SNAP_ENTRIES: usize = 256;
/// Maximum extra machine-code bytes allowed for the vector macro.
const MAX_EXTRA_BYTES: u32 = 512;
/// Maximum DAG nodes per lane expression.
pub(crate) const MAX_NODES: usize = 16;
/// Maximum distinct read streams per map.
pub(crate) const MAX_READS: usize = 2;
/// Maximum distinct invariant uniform scalars per map.
pub(crate) const MAX_UNIFORMS: usize = 2;
/// Maximum scalar strip copies supported in one body.
const MAX_STRIP: usize = 4;

/// Why a candidate loop trace was not vectorized.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reject {
    /// Loop shape, PHI count/type, DAG structure, or instruction budget did not match.
    Shape,
    /// Body guard set, phase, or comparison form was not implied by the vector bounds.
    Guard,
    /// Element address did not come from the exact typed-array field graph or mixed widths.
    View,
    /// Cross-iteration dependence, out-of-order access, or unsafe preheader effect.
    Dependence,
    /// `POLL`, terminal latch, or earlier body snapshot violated scalar-boundary rules.
    Snapshot,
    /// Modeled vector work did not save enough instructions or exceeded size/threshold limits.
    Cost,
    /// Insufficient free registers at emission; declined to ordinary scalar lowering.
    Pressure,
}

impl Reject {
    /// Short name for listing diagnostics.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Shape => "shape",
            Self::Guard => "guard",
            Self::View => "view",
            Self::Dependence => "dependence",
            Self::Snapshot => "snapshot",
            Self::Cost => "cost",
            Self::Pressure => "pressure",
        }
    }
}

/// Element width and vectorization factor for a planned map.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ElemMode {
    /// 64-bit IEEE-754 float (`Float64Array`): VF=2, IC=2 (4 elements / 32 bytes per chunk).
    F64,
    /// 32-bit integer (`Int32Array` or `Uint32Array`): VF=4, IC=1 (4 elements / 16 bytes per chunk).
    W32,
}

impl ElemMode {
    /// Log2 element byte size (`3` for `F64`, `2` for `W32`).
    pub const fn shift(self) -> u32 {
        match self {
            Self::F64 => 3,
            Self::W32 => 2,
        }
    }

    /// Short label for listing diagnostics.
    pub const fn label(self) -> &'static str {
        match self {
            Self::F64 => "f64x2x2",
            Self::W32 => "w32x4",
        }
    }
}

/// Outcome recorded for optional listing diagnostics when `X2_JIT_VEC` is active.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VectorStatus {
    /// Vector loop macro emitted at `advance`.
    Emitted {
        /// Vector lane mode (`f64x2x2` or `w32x4`).
        mode: ElemMode,
        /// Scalar strip count (`1`, `2`, or `4`).
        scalar_strip: u8,
        /// Number of lane arithmetic/shift operations in the DAG.
        op_count: u8,
        /// Minimum remaining elements required to enter the vector loop.
        threshold: u32,
    },
    /// Bounded 4-lane SLP packet(s) emitted inside the loop body.
    SlpEmitted {
        /// Number of emitted SLP packets in the loop body.
        packets: u8,
        /// Total 4-lane outputs across emitted packets.
        outputs: u8,
        /// Total vector ALU/shift operations across emitted packets.
        ops: u8,
    },
    /// Rejected during planning or preflight register-pressure check.
    Rejected(Reject),
}

/// Active read-only vectorization plan for one trace assembly.
#[derive(Clone, Debug)]
pub(crate) enum VectorPlan {
    /// Counted loop map expansion at `advance` (Increments 1 & 2).
    Map(MapPlan),
    /// Bounded 4-lane SLP packet(s) inside guard-free loop regions (Increment 3).
    Slp(slp::SlpPlan),
}

impl VectorPlan {
    #[inline]
    pub fn extra_uses(&self, r: IrRef, f: impl FnMut(IrRef)) {
        match self {
            Self::Map(plan) => plan.extra_uses(r, f),
            Self::Slp(plan) => plan.extra_uses(r, f),
        }
    }

    pub fn diagnostic_anchor(&self, fallback: IrRef) -> IrRef {
        match self {
            Self::Map(plan) => plan.advance,
            Self::Slp(plan) => plan.packets.first().map_or(fallback, |p| p.anchor),
        }
    }
}

/// One typed-array stream (`view` object and its invariant `first` element pointer).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stream {
    pub view: IrRef,
    pub first: IrRef,
}

impl Stream {
    const EMPTY: Self = Self {
        view: IrRef(0),
        first: IrRef(0),
    };
}

/// Alias classification of a read stream relative to the write stream.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Alias {
    /// Same view and `first` pointer as the write stream, with all reads preceding the write.
    IdenticalInPlace,
    /// Distinct views already proved disjoint by a pre-`LOOP` byte-span guard.
    ProvenDisjoint,
    /// Distinct views requiring a one-time runtime check (disjoint byte spans or identical `first`).
    NeedsSpanCheck,
}

/// Supported unary lane operation (`W32` mode).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VecUnOp {
    /// Bitwise NOT (`not.16b`).
    Bnot,
    /// Wrapping 32-bit negate (`neg.4s`).
    Neg,
}

/// Supported binary lane operation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VecBinOp {
    Fadd,
    Fsub,
    Fmul,
    Add,
    Sub,
    Mul,
    Band,
    Bor,
    Bxor,
}

/// Supported immediate 32-bit shift operation (`amount in 1..=31`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VecShiftOp {
    /// Logical left shift (`shl.4s`).
    Shl,
    /// Signed arithmetic right shift (`sshr.4s`).
    Sshr,
    /// Unsigned logical right shift (`ushr.4s`).
    Ushr,
}

/// One plan-local SSA node in the per-lane expression DAG.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Node {
    /// Load element from `reads[stream]`.
    Load(u8),
    /// Broadcast invariant scalar `uniforms[idx]`.
    Uniform(u8),
    /// Materialized 32-bit lane index ramp `[j, j+1, j+2, j+3]`.
    Ramp,
    /// Unary operation on node `a`.
    Un { op: VecUnOp, a: u8 },
    /// Binary operation on nodes `(a, b)` preserving exact left/right operand order.
    Bin { op: VecBinOp, a: u8, b: u8 },
    /// Immediate 32-bit shift on node `a` by `amount` (`1..=31`).
    ShiftImm { op: VecShiftOp, a: u8, amount: u8 },
}

/// Immutable plan for expanding `advance = ADD(prev, delta)` into a bounded packed map loop.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MapPlan {
    /// Element mode (`F64` or `W32`).
    pub mode: ElemMode,
    /// The terminal scalar index update (`ADD.i64(prev, delta)`) expanded at codegen.
    pub advance: IrRef,
    /// Non-constant operand of `advance`.
    pub prev: IrRef,
    /// Pre-`LOOP` left operand of the single `I64` `PHI`.
    pub left: IrRef,
    /// Write stream (`view` and invariant `first`).
    pub write: Stream,
    /// Distinct read streams (`reads[..read_count]`).
    pub reads: [Stream; MAX_READS],
    /// Alias classification of each read stream against `write`.
    pub read_alias: [Alias; MAX_READS],
    /// Number of distinct read streams (`0..=2`).
    pub read_count: u8,
    /// Invariant `I64` upper bound (`n`, may be `KI64`).
    pub limit: IrRef,
    /// Literal positive increment of `advance` (`1..=4`).
    pub delta: u8,
    /// Scalar strip count already present in the trace body (`1`, `2`, or `4`).
    pub scalar_strip: u8,
    /// Distinct invariant scalars broadcast into vector lanes (`uniforms[..uniform_count]`).
    pub uniforms: [IrRef; MAX_UNIFORMS],
    /// Number of uniform scalars (`0..=2`).
    pub uniform_count: u8,
    /// Plan-local lane expression DAG (`nodes[..node_count]`); stored root is `nodes[node_count - 1]`.
    pub nodes: [Node; MAX_NODES],
    /// Number of valid nodes (`1..=MAX_NODES`).
    pub node_count: u8,
    /// Number of arithmetic/bitwise/shift nodes (`Un`, `Bin`, `ShiftImm`).
    pub alu_ops: u8,
    /// True if `nodes` contains `Node::Ramp`.
    pub uses_ramp: bool,
    /// Minimum remaining elements `n - j` required to enter the vector loop (multiple of 4).
    pub threshold: u32,
}

impl MapPlan {
    /// Enumerates every extra operand read by `advance`'s vector lowering (deduplicated), so
    /// register use indexing and weights account for them.
    #[inline]
    pub fn extra_uses(&self, r: IrRef, mut f: impl FnMut(IrRef)) {
        if r != self.advance {
            return;
        }
        let mut seen = [IrRef(0); 10];
        let mut n = 0_usize;
        let mut emit = |arg: IrRef| {
            if !seen[..n].contains(&arg) {
                seen[n] = arg;
                n += 1;
                f(arg);
            }
        };
        emit(self.write.view);
        emit(self.write.first);
        for i in 0..usize::from(self.read_count) {
            emit(self.reads[i].view);
            emit(self.reads[i].first);
        }
        emit(self.limit);
        for i in 0..usize::from(self.uniform_count) {
            emit(self.uniforms[i]);
        }
    }

    /// Number of distinct typed-array views checked at runtime (`1..=3`).
    #[cfg(test)]
    pub fn distinct_views(&self) -> u32 {
        let mut count = 1_u32;
        for i in 0..usize::from(self.read_count) {
            if self.reads[i].view != self.write.view
                && (i == 0 || self.reads[i].view != self.reads[0].view)
            {
                count += 1;
            }
        }
        count
    }

    /// Number of read streams requiring a runtime byte-span check (`0..=2`).
    pub fn span_check_count(&self) -> u32 {
        let mut count = 0_u32;
        for i in 0..usize::from(self.read_count) {
            if self.read_alias[i] == Alias::NeedsSpanCheck {
                count += 1;
            }
        }
        count
    }
}

/// Per-instruction classification within the scanned loop body.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BodyVal {
    Idx { off: u8, used: bool },
    ScaledIdx { off: u8, used: bool },
    ElemAddr {
        first: IrRef,
        off: u8,
        mode: ElemMode,
        used: bool,
    },
    Lane { copy: u8, node: u8, used: bool },
    Effect,
}

/// Fixed-capacity sorted map of body `IrRef`s (no heap allocation).
struct BodyTable {
    refs: [IrRef; MAX_BODY_INS],
    vals: [BodyVal; MAX_BODY_INS],
    len: usize,
}

impl BodyTable {
    const fn new() -> Self {
        Self {
            refs: [IrRef(0); MAX_BODY_INS],
            vals: [BodyVal::Effect; MAX_BODY_INS],
            len: 0,
        }
    }

    fn push(&mut self, r: IrRef, val: BodyVal) -> Result<(), Reject> {
        if self.len >= MAX_BODY_INS {
            return Err(Reject::Shape);
        }
        self.refs[self.len] = r;
        self.vals[self.len] = val;
        self.len += 1;
        Ok(())
    }

    fn index_of(&self, r: IrRef) -> Option<usize> {
        self.refs[..self.len].binary_search(&r).ok()
    }

    fn get(&self, r: IrRef) -> Option<BodyVal> {
        self.index_of(r).map(|i| self.vals[i])
    }

    fn mark_used(&mut self, r: IrRef) {
        if let Some(i) = self.index_of(r) {
            match &mut self.vals[i] {
                BodyVal::Idx { used, .. }
                | BodyVal::ScaledIdx { used, .. }
                | BodyVal::ElemAddr { used, .. }
                | BodyVal::Lane { used, .. } => *used = true,
                BodyVal::Effect => {}
            }
        }
    }

    fn offset_of(&self, left: IrRef, r: IrRef) -> Option<u8> {
        if r == left {
            return Some(0);
        }
        match self.get(r)? {
            BodyVal::Idx { off, .. } => Some(off),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
struct CopyInfo {
    first_mem_ref: IrRef,
    load_refs: [IrRef; MAX_READS],
    load_seen: [bool; MAX_READS],
    store_ref: IrRef,
    nodes: [Node; MAX_NODES],
    node_count: u8,
    root_node: u8,
    done: bool,
}

impl CopyInfo {
    const EMPTY: Self = Self {
        first_mem_ref: IrRef(0),
        load_refs: [IrRef(0); MAX_READS],
        load_seen: [false; MAX_READS],
        store_ref: IrRef(0),
        nodes: [Node::Ramp; MAX_NODES],
        node_count: 0,
        root_node: 0,
        done: false,
    };

    fn push_node(&mut self, node: Node) -> Result<u8, Reject> {
        if usize::from(self.node_count) >= MAX_NODES {
            return Err(Reject::Shape);
        }
        let id = self.node_count;
        self.nodes[usize::from(id)] = node;
        self.node_count += 1;
        Ok(id)
    }

    fn get_or_push_uniform(&mut self, uidx: u8) -> Result<u8, Reject> {
        for i in 0..usize::from(self.node_count) {
            if self.nodes[i] == Node::Uniform(uidx) {
                return Ok(i as u8);
            }
        }
        self.push_node(Node::Uniform(uidx))
    }

    fn get_or_push_ramp(&mut self) -> Result<u8, Reject> {
        for i in 0..usize::from(self.node_count) {
            if self.nodes[i] == Node::Ramp {
                return Ok(i as u8);
            }
        }
        self.push_node(Node::Ramp)
    }
}

#[derive(Clone, Copy)]
enum BodyGuard {
    Limit {
        r: IrRef,
        off: u8,
        idx: IrRef,
        lim: IrRef,
    },
    Abc {
        r: IrRef,
        off: u8,
        len: IrRef,
    },
}

#[inline]
const fn is_invariant(lp: IrRef, left: IrRef, r: IrRef) -> bool {
    r.is_const() || (r.0 < lp.0 && r.0 != left.0)
}

#[inline]
fn is_invariant_ty(ir: &IrBuf, lp: IrRef, left: IrRef, r: IrRef, ty: IrType) -> bool {
    is_invariant(lp, left, r)
        && r != IrRef::BASE
        && r != IrRef::TH
        && ir.ty(r).base() == ty
}

#[inline]
fn is_invariant_w32(ir: &IrBuf, lp: IrRef, left: IrRef, r: IrRef) -> bool {
    is_invariant(lp, left, r)
        && r != IrRef::BASE
        && r != IrRef::TH
        && matches!(ir.ty(r).base(), IrType::I64 | IrType::I32 | IrType::U32)
}

/// Recognizes an affine element address in `F64` (`AREF(first, idx)`) or `W32`
/// (`ADD.ptr(first, BSHL.i64(idx, 2))`) form.
fn affine_access(
    ir: &IrBuf,
    table: &mut BodyTable,
    lp: IrRef,
    left: IrRef,
    advance: IrRef,
    r: IrRef,
) -> Result<Option<(IrRef, u8, ElemMode)>, Reject> {
    let ins = ir.ins(r);
    match ins.op() {
        IrOp::AREF if ins.t.base() == IrType::PTR && !ins.t.is_guard() => {
            let (base, idx) = (ins.ref1(), ins.ref2());
            if !is_invariant_ty(ir, lp, left, base, IrType::PTR) || idx == advance {
                return Err(Reject::View);
            }
            let off = table.offset_of(left, idx).ok_or(Reject::Dependence)?;
            if usize::from(off) >= MAX_STRIP {
                return Err(Reject::Dependence);
            }
            if idx != left {
                table.mark_used(idx);
            }
            Ok(Some((base, off, ElemMode::F64)))
        }
        IrOp::ADD if ins.t.base() == IrType::PTR && !ins.t.is_guard() => {
            let (a, b) = (ins.ref1(), ins.ref2());
            let (base, scaled) = if is_invariant_ty(ir, lp, left, a, IrType::PTR) {
                (a, b)
            } else if is_invariant_ty(ir, lp, left, b, IrType::PTR) {
                (b, a)
            } else {
                return Err(Reject::View);
            };
            let Some(BodyVal::ScaledIdx { off, .. }) = table.get(scaled) else {
                return Err(Reject::Dependence);
            };
            if usize::from(off) >= MAX_STRIP {
                return Err(Reject::Dependence);
            }
            table.mark_used(scaled);
            Ok(Some((base, off, ElemMode::W32)))
        }
        _ => Ok(None),
    }
}

/// Classifies the alias relation between a read stream and the write stream.
fn classify_alias(ir: &IrBuf, lp: IrRef, read: Stream, write: Stream) -> Alias {
    if read.first == write.first && read.view == write.view {
        Alias::IdenticalInPlace
    } else if spans_apart_structural(ir, read.view, write.view, lp) {
        Alias::ProvenDisjoint
    } else {
        Alias::NeedsSpanCheck
    }
}

/// Register-mode-independent structural match for a pre-`LOOP` `views_apart` byte-span guard
/// (`GE (MAX first_a first_b) (MIN end_a end_b)` with no intervening `CALLS`/`CALLG`).
fn spans_apart_structural(ir: &IrBuf, a: IrRef, b: IrRef, lp: IrRef) -> bool {
    if a == b {
        return false;
    }
    let span_end = |r: IrRef, view: IrRef, field: Field| -> bool {
        if r.is_const() || ir.op(r) != IrOp::ADD {
            return false;
        }
        let ins = ir.ins(r);
        let (word, end) = (ins.ref1(), ins.ref2());
        let fload = |x: IrRef, f: Field| {
            !x.is_const()
                && ir.op(x) == IrOp::FLOAD
                && ir.ins(x).ref1() == view
                && ir.ins(x).op2 == f as u16
        };
        !word.is_const()
            && ir.op(word) == IrOp::XLOAD
            && ir.ty(word).base() == IrType::I64
            && fload(ir.ins(word).ref1(), Field::JsTaCell)
            && fload(end, field)
    };
    let pair = |r: IrRef, op: IrOp, field: Field| -> bool {
        if r.is_const() || ir.op(r) != op {
            return false;
        }
        let ins = ir.ins(r);
        let (x, y) = (ins.ref1(), ins.ref2());
        (span_end(x, a, field) && span_end(y, b, field))
            || (span_end(x, b, field) && span_end(y, a, field))
    };
    let mut apart = false;
    for raw in IrRef::FIRST.0..lp.0 {
        let r = IrRef(raw);
        let ins = ir.ins(r);
        match ins.op() {
            IrOp::CALLS | IrOp::CALLG => apart = false,
            IrOp::GE if ins.t.is_guard() => {
                if pair(ins.ref1(), IrOp::MAX, Field::JsTaByteOffset)
                    && pair(ins.ref2(), IrOp::MIN, Field::JsTaByteEnd)
                {
                    apart = true;
                }
            }
            _ => {}
        }
    }
    apart
}

/// Attempts to build a read-only vectorization plan for the counted typed-array map in `ir`
/// whose `LOOP` sits at `lp` and whose loop header bytecode PC is `header`.
pub(crate) fn plan_map(ir: &IrBuf, lp: IrRef, header: u32, target: VectorTarget) -> Result<MapPlan, Reject> {
    if ir.assembled || lp < IrRef::FIRST || lp >= ir.nins() || ir.op(lp) != IrOp::LOOP {
        return Err(Reject::Shape);
    }

    // 1. Structural check across the trace: one LOOP, no RENAME, one terminal POLL, one I64 PHI.
    let mut poll = None;
    let mut phi = None;
    let mut non_nop_body = 0_usize;

    for r in ir.inst_refs() {
        let ins = ir.ins(r);
        let op = ins.op();
        if op == IrOp::RENAME {
            return Err(Reject::Shape);
        }
        if op == IrOp::LOOP && r != lp {
            return Err(Reject::Shape);
        }
        if r < lp {
            if op == IrOp::PHI {
                return Err(Reject::Shape);
            }
            continue;
        }
        if r == lp {
            continue;
        }
        if ir.sink_tags && matches!(ins.r(), RID_SINK | RID_SUNK) {
            return Err(Reject::Shape);
        }
        if op == IrOp::NOP {
            continue;
        }
        non_nop_body += 1;
        if non_nop_body > MAX_BODY_INS {
            return Err(Reject::Shape);
        }
        match op {
            IrOp::POLL => {
                if poll.is_some() || phi.is_some() {
                    return Err(Reject::Shape);
                }
                poll = Some(r);
            }
            IrOp::PHI => {
                if poll.is_none() || phi.is_some() {
                    return Err(Reject::Shape);
                }
                phi = Some(r);
            }
            _ if poll.is_some() => return Err(Reject::Shape),
            _ => {}
        }
    }

    let poll = poll.ok_or(Reject::Shape)?;
    let phi = phi.ok_or(Reject::Shape)?;
    let phi_ins = ir.ins(phi);
    if phi_ins.t.base() != IrType::I64 || phi_ins.t.is_guard() {
        return Err(Reject::Shape);
    }
    let left = phi_ins.ref1();
    let advance = phi_ins.ref2();
    if left.is_const()
        || left >= lp
        || left == IrRef::BASE
        || left == IrRef::TH
        || ir.ty(left).base() != IrType::I64
    {
        return Err(Reject::Shape);
    }
    if advance.is_const()
        || advance <= lp
        || advance >= poll
        || ir.ty(advance).base() != IrType::I64
    {
        return Err(Reject::Shape);
    }

    // 2. Forward walk over the body (lp+1 .. poll).
    let mut table = BodyTable::new();
    let mut copies = [CopyInfo::EMPTY; MAX_STRIP];
    let mut num_stores = 0_usize;
    let mut mode: Option<ElemMode> = None;
    let mut write_first: Option<IrRef> = None;
    let mut read_firsts = [IrRef(0); MAX_READS];
    let mut read_count = 0_usize;
    let mut uniforms = [IrRef(0); MAX_UNIFORMS];
    let mut uniform_count = 0_usize;
    let mut demand: Option<WordDemand> = None;
    let mut advance_prev: Option<IrRef> = None;
    let mut advance_delta = 0_u8;
    let mut advance_off = 0_u8;
    let mut index_adds = 0_u32;

    let mut guards = [BodyGuard::Abc {
        r: IrRef(0),
        off: 0,
        len: IrRef(0),
    }; MAX_BODY_INS];
    let mut num_guards = 0_usize;

    let register_uniform = |uniforms: &mut [IrRef; MAX_UNIFORMS],
                            uniform_count: &mut usize,
                            u: IrRef|
     -> Result<u8, Reject> {
        for i in 0..*uniform_count {
            if uniforms[i] == u {
                return Ok(i as u8);
            }
        }
        if *uniform_count >= MAX_UNIFORMS {
            return Err(Reject::Shape);
        }
        let idx = *uniform_count;
        uniforms[idx] = u;
        *uniform_count += 1;
        Ok(idx as u8)
    };

    let register_read = |read_firsts: &mut [IrRef; MAX_READS],
                         read_count: &mut usize,
                         first: IrRef|
     -> Result<u8, Reject> {
        for i in 0..*read_count {
            if read_firsts[i] == first {
                return Ok(i as u8);
            }
        }
        if *read_count >= MAX_READS {
            return Err(Reject::Shape);
        }
        let idx = *read_count;
        read_firsts[idx] = first;
        *read_count += 1;
        Ok(idx as u8)
    };

    for raw in (lp.0 + 1)..poll.0 {
        let r = IrRef(raw);
        let ins = ir.ins(r);
        let op = ins.op();
        if op == IrOp::NOP {
            continue;
        }
        if op.is_call_point()
            || op.is_atomic()
            || matches!(op, IrOp::OBAR | IrOp::ABAR | IrOp::PROF)
        {
            return Err(Reject::Dependence);
        }

        if ins.t.is_guard() {
            let guard = match op {
                IrOp::LT | IrOp::ULT => {
                    let (idx, lim) = (ins.ref1(), ins.ref2());
                    if ir.ty(idx).base() != IrType::I64
                        || !is_invariant_ty(ir, lp, left, lim, IrType::I64)
                    {
                        return Err(Reject::Guard);
                    }
                    let off = table.offset_of(left, idx).ok_or(Reject::Guard)?;
                    if idx != left {
                        table.mark_used(idx);
                    }
                    BodyGuard::Limit { r, off, idx, lim }
                }
                IrOp::GT | IrOp::UGT => {
                    let (lim, idx) = (ins.ref1(), ins.ref2());
                    if ir.ty(idx).base() != IrType::I64
                        || !is_invariant_ty(ir, lp, left, lim, IrType::I64)
                    {
                        return Err(Reject::Guard);
                    }
                    let off = table.offset_of(left, idx).ok_or(Reject::Guard)?;
                    if idx != left {
                        table.mark_used(idx);
                    }
                    BodyGuard::Limit { r, off, idx, lim }
                }
                IrOp::ABC => {
                    let (len, idx) = (ins.ref1(), ins.ref2());
                    if idx == advance
                        || ir.ty(idx).base() != IrType::I64
                        || !is_invariant_ty(ir, lp, left, len, IrType::I64)
                    {
                        return Err(Reject::Guard);
                    }
                    let off = table.offset_of(left, idx).ok_or(Reject::Guard)?;
                    if usize::from(off) >= MAX_STRIP {
                        return Err(Reject::Guard);
                    }
                    if idx != left {
                        table.mark_used(idx);
                    }
                    BodyGuard::Abc { r, off, len }
                }
                _ => return Err(Reject::Guard),
            };
            guards[num_guards] = guard;
            num_guards += 1;
            table.push(r, BodyVal::Effect)?;
            continue;
        }

        // Affine element addressing: AREF (F64) or ADD.ptr(first, BSHL(idx, 2)) (W32).
        if let Some((first, off, addr_mode)) = affine_access(ir, &mut table, lp, left, advance, r)?
        {
            match mode {
                None => mode = Some(addr_mode),
                Some(m) if m == addr_mode => {}
                Some(_) => return Err(Reject::View),
            }
            table.push(
                r,
                BodyVal::ElemAddr {
                    first,
                    off,
                    mode: addr_mode,
                    used: false,
                },
            )?;
            continue;
        }

        match op {
            // Induction index update `ADD.i64(idx, 1..=4)`, OR W32 lane `ADD`.
            IrOp::ADD if ins.t.base() == IrType::I64 => {
                let (a, b) = (ins.ref1(), ins.ref2());
                let is_ind = if let Some(k) = decode_pos_ki64(ir, b) {
                    table.offset_of(left, a).map(|base_off| (a, base_off, k))
                } else if let Some(k) = decode_pos_ki64(ir, a) {
                    table.offset_of(left, b).map(|base_off| (b, base_off, k))
                } else {
                    None
                };
                if let Some((base, base_off, k_ref)) = is_ind
                    && base != advance
                    && base_off.checked_add(k_ref).is_some_and(|o| usize::from(o) <= MAX_STRIP)
                {
                    let new_off = base_off + k_ref;
                    if base != left {
                        table.mark_used(base);
                    }
                    index_adds += 1;
                    if r == advance {
                        advance_prev = Some(base);
                        advance_delta = k_ref;
                        advance_off = new_off;
                    }
                    table.push(
                        r,
                        BodyVal::Idx {
                            off: new_off,
                            used: r == advance,
                        },
                    )?;
                } else {
                    // Must be a W32 lane ADD.
                    if mode == Some(ElemMode::F64) || r == advance {
                        return Err(Reject::Shape);
                    }
                    mode = Some(ElemMode::W32);
                    let (copy, node) = match_w32_bin(
                        ir,
                        &mut table,
                        &mut copies,
                        &mut uniforms,
                        &mut uniform_count,
                        register_uniform,
                        lp,
                        left,
                        num_stores,
                        VecBinOp::Add,
                        a,
                        b,
                    )?;
                    table.push(
                        r,
                        BodyVal::Lane {
                            copy,
                            node,
                            used: false,
                        },
                    )?;
                }
            }

            // Byte-offset scaling `BSHL.i64(idx, 2)` OR W32 lane shift left.
            IrOp::BSHL if ins.t.base() == IrType::I64 => {
                let (a, b) = (ins.ref1(), ins.ref2());
                let shift = decode_shift_ki64(ir, b).ok_or(Reject::Shape)?;
                if shift == 2
                    && a != advance
                    && let Some(off) = table.offset_of(left, a)
                    && usize::from(off) < MAX_STRIP
                {
                    if a != left {
                        table.mark_used(a);
                    }
                    table.push(r, BodyVal::ScaledIdx { off, used: false })?;
                } else {
                    if mode == Some(ElemMode::F64) {
                        return Err(Reject::Shape);
                    }
                    mode = Some(ElemMode::W32);
                    let (copy, src_node) = resolve_w32_operand(
                        ir,
                        &mut table,
                        &mut copies,
                        &mut uniforms,
                        &mut uniform_count,
                        register_uniform,
                        lp,
                        left,
                        num_stores,
                        a,
                    )?
                    .ok_or(Reject::Shape)?;
                    let node = if shift == 0 {
                        src_node
                    } else {
                        copies[usize::from(copy)].push_node(Node::ShiftImm {
                            op: VecShiftOp::Shl,
                            a: src_node,
                            amount: shift,
                        })?
                    };
                    table.push(
                        r,
                        BodyVal::Lane {
                            copy,
                            node,
                            used: false,
                        },
                    )?;
                }
            }

            // W32 signed/unsigned right shifts: require exact width proof from opt::narrow.
            IrOp::BSAR | IrOp::BSHR if ins.t.base() == IrType::I64 => {
                if mode == Some(ElemMode::F64) {
                    return Err(Reject::Shape);
                }
                mode = Some(ElemMode::W32);
                let (a, b) = (ins.ref1(), ins.ref2());
                let shift = decode_shift_ki64(ir, b).ok_or(Reject::Shape)?;
                let wd = demand.get_or_insert_with(|| WordDemand::compute(ir, lp));
                if shift > 0 {
                    let width_ok = if op == IrOp::BSAR {
                        wd.is_i32(ir, a)
                    } else {
                        wd.is_u32(ir, a)
                    };
                    if !width_ok {
                        return Err(Reject::Shape);
                    }
                }
                let (copy, src_node) = resolve_w32_operand(
                    ir,
                    &mut table,
                    &mut copies,
                    &mut uniforms,
                    &mut uniform_count,
                    register_uniform,
                    lp,
                    left,
                    num_stores,
                    a,
                )?
                .ok_or(Reject::Shape)?;
                let node = if shift == 0 {
                    src_node
                } else {
                    let sop = if op == IrOp::BSAR {
                        VecShiftOp::Sshr
                    } else {
                        VecShiftOp::Ushr
                    };
                    copies[usize::from(copy)].push_node(Node::ShiftImm {
                        op: sop,
                        a: src_node,
                        amount: shift,
                    })?
                };
                table.push(
                    r,
                    BodyVal::Lane {
                        copy,
                        node,
                        used: false,
                    },
                )?;
            }

            // W32 binary ops (SUB, MUL, BAND, BOR, BXOR on i64).
            IrOp::SUB | IrOp::MUL | IrOp::BAND | IrOp::BOR | IrOp::BXOR
                if ins.t.base() == IrType::I64 =>
            {
                if mode == Some(ElemMode::F64) {
                    return Err(Reject::Shape);
                }
                mode = Some(ElemMode::W32);
                let bop = match op {
                    IrOp::SUB => VecBinOp::Sub,
                    IrOp::MUL => VecBinOp::Mul,
                    IrOp::BAND => VecBinOp::Band,
                    IrOp::BOR => VecBinOp::Bor,
                    IrOp::BXOR => VecBinOp::Bxor,
                    _ => unreachable!(),
                };
                let (copy, node) = match_w32_bin(
                    ir,
                    &mut table,
                    &mut copies,
                    &mut uniforms,
                    &mut uniform_count,
                    register_uniform,
                    lp,
                    left,
                    num_stores,
                    bop,
                    ins.ref1(),
                    ins.ref2(),
                )?;
                table.push(
                    r,
                    BodyVal::Lane {
                        copy,
                        node,
                        used: false,
                    },
                )?;
            }

            // W32 unary ops (BNOT, NEG on i64).
            IrOp::BNOT | IrOp::NEG if ins.t.base() == IrType::I64 => {
                if mode == Some(ElemMode::F64) {
                    return Err(Reject::Shape);
                }
                mode = Some(ElemMode::W32);
                let uop = if op == IrOp::BNOT {
                    VecUnOp::Bnot
                } else {
                    VecUnOp::Neg
                };
                let (copy, src_node) = resolve_w32_operand(
                    ir,
                    &mut table,
                    &mut copies,
                    &mut uniforms,
                    &mut uniform_count,
                    register_uniform,
                    lp,
                    left,
                    num_stores,
                    ins.ref1(),
                )?
                .ok_or(Reject::Shape)?;
                let node = copies[usize::from(copy)].push_node(Node::Un {
                    op: uop,
                    a: src_node,
                })?;
                table.push(
                    r,
                    BodyVal::Lane {
                        copy,
                        node,
                        used: false,
                    },
                )?;
            }

            // Transparent 32<->64 conversions in W32 mode.
            IrOp::CONV => {
                if mode == Some(ElemMode::F64) {
                    return Err(Reject::Shape);
                }
                let src = conv_src(ins.op2).base();
                let dst = conv_dst(ins.op2).base();
                let valid_w32_conv = matches!(
                    (src, dst),
                    (IrType::I32 | IrType::U32, IrType::I64)
                        | (IrType::I64, IrType::I32 | IrType::U32)
                );
                if !valid_w32_conv {
                    return Err(Reject::Shape);
                }
                mode = Some(ElemMode::W32);
                let (copy, node) = resolve_w32_operand(
                    ir,
                    &mut table,
                    &mut copies,
                    &mut uniforms,
                    &mut uniform_count,
                    register_uniform,
                    lp,
                    left,
                    num_stores,
                    ins.ref1(),
                )?
                .ok_or(Reject::Shape)?;
                table.push(
                    r,
                    BodyVal::Lane {
                        copy,
                        node,
                        used: false,
                    },
                )?;
            }

            // Element load (`XLOAD.flt #3` for F64, `XLOAD.{i32|u32} #2` for W32).
            IrOp::XLOAD => {
                let load_mode = match (ins.t.base(), ins.op2) {
                    (IrType::FLT, 3) => ElemMode::F64,
                    (IrType::I32 | IrType::U32, 2) => ElemMode::W32,
                    _ => return Err(Reject::View),
                };
                if load_mode == ElemMode::W32 {
                    let _ = demand.get_or_insert_with(|| WordDemand::compute(ir, lp));
                }
                match mode {
                    None => mode = Some(load_mode),
                    Some(m) if m == load_mode => {}
                    Some(_) => return Err(Reject::View),
                }
                let ptr = ins.ref1();
                let Some(BodyVal::ElemAddr {
                    first,
                    off,
                    mode: addr_mode,
                    ..
                }) = table.get(ptr)
                else {
                    return Err(Reject::View);
                };
                if addr_mode != load_mode {
                    return Err(Reject::View);
                }
                if usize::from(off) != num_stores || num_stores >= MAX_STRIP {
                    return Err(Reject::Dependence);
                }
                table.mark_used(ptr);
                let sid = register_read(&mut read_firsts, &mut read_count, first)?;
                let slot = &mut copies[num_stores];
                if slot.load_seen[usize::from(sid)] {
                    return Err(Reject::Dependence);
                }
                slot.load_seen[usize::from(sid)] = true;
                slot.load_refs[usize::from(sid)] = r;
                if slot.first_mem_ref.0 == 0 {
                    slot.first_mem_ref = r;
                }
                let node = slot.push_node(Node::Load(sid))?;
                table.push(
                    r,
                    BodyVal::Lane {
                        copy: num_stores as u8,
                        node,
                        used: false,
                    },
                )?;
            }

            // F64 lane arithmetic (`ADD`, `SUB`, `MUL` on `FLT`).
            IrOp::ADD | IrOp::SUB | IrOp::MUL if ins.t.base() == IrType::FLT => {
                if mode == Some(ElemMode::W32) {
                    return Err(Reject::Shape);
                }
                mode = Some(ElemMode::F64);
                let bop = match op {
                    IrOp::ADD => VecBinOp::Fadd,
                    IrOp::SUB => VecBinOp::Fsub,
                    IrOp::MUL => VecBinOp::Fmul,
                    _ => unreachable!(),
                };
                let (a, b) = (ins.ref1(), ins.ref2());
                let (copy, na, nb) = match (table.get(a), table.get(b)) {
                    (Some(BodyVal::Lane { copy: ca, node: na, .. }), Some(BodyVal::Lane { copy: cb, node: nb, .. })) => {
                        if ca != cb || usize::from(ca) != num_stores {
                            return Err(Reject::Dependence);
                        }
                        table.mark_used(a);
                        table.mark_used(b);
                        (ca, na, nb)
                    }
                    (Some(BodyVal::Lane { copy: ca, node: na, .. }), _) => {
                        if usize::from(ca) != num_stores {
                            return Err(Reject::Dependence);
                        }
                        if !is_invariant_ty(ir, lp, left, b, IrType::FLT) {
                            return Err(Reject::Dependence);
                        }
                        table.mark_used(a);
                        let uidx = register_uniform(&mut uniforms, &mut uniform_count, b)?;
                        let nb = copies[usize::from(ca)].get_or_push_uniform(uidx)?;
                        (ca, na, nb)
                    }
                    (_, Some(BodyVal::Lane { copy: cb, node: nb, .. })) => {
                        if usize::from(cb) != num_stores {
                            return Err(Reject::Dependence);
                        }
                        if !is_invariant_ty(ir, lp, left, a, IrType::FLT) {
                            return Err(Reject::Dependence);
                        }
                        table.mark_used(b);
                        let uidx = register_uniform(&mut uniforms, &mut uniform_count, a)?;
                        let na = copies[usize::from(cb)].get_or_push_uniform(uidx)?;
                        (cb, na, nb)
                    }
                    _ => return Err(Reject::Shape),
                };
                let node = copies[usize::from(copy)].push_node(Node::Bin {
                    op: bop,
                    a: na,
                    b: nb,
                })?;
                table.push(
                    r,
                    BodyVal::Lane {
                        copy,
                        node,
                        used: false,
                    },
                )?;
            }

            // Element store (`XSTORE ptr flt` for F64, `XSTORE ptr {i32|u32}` for W32).
            IrOp::XSTORE => {
                let (ptr, val) = (ins.ref1(), ins.ref2());
                let store_mode = match ir.ty(val).base() {
                    IrType::FLT => ElemMode::F64,
                    IrType::I32 | IrType::U32 => ElemMode::W32,
                    _ => return Err(Reject::View),
                };
                match mode {
                    None => mode = Some(store_mode),
                    Some(m) if m == store_mode => {}
                    Some(_) => return Err(Reject::View),
                }
                let Some(BodyVal::ElemAddr {
                    first,
                    off,
                    mode: addr_mode,
                    ..
                }) = table.get(ptr)
                else {
                    return Err(Reject::View);
                };
                if addr_mode != store_mode {
                    return Err(Reject::View);
                }
                let k = usize::from(off);
                if k != num_stores || k >= MAX_STRIP || copies[k].done {
                    return Err(Reject::Dependence);
                }
                match write_first {
                    None => write_first = Some(first),
                    Some(wf) if wf == first => {}
                    Some(_) => return Err(Reject::View),
                }
                let Some(BodyVal::Lane {
                    copy,
                    node: root_node,
                    ..
                }) = table.get(val)
                else {
                    return Err(Reject::Shape);
                };
                if usize::from(copy) != k {
                    return Err(Reject::Dependence);
                }
                table.mark_used(ptr);
                table.mark_used(val);
                let slot = &mut copies[k];
                if slot.first_mem_ref.0 == 0 {
                    slot.first_mem_ref = r;
                }
                slot.store_ref = r;
                slot.root_node = root_node;
                slot.done = true;
                num_stores += 1;
                table.push(r, BodyVal::Effect)?;
            }

            op if op.is_memory_store() || op.info().side_effect() => {
                return Err(Reject::Dependence);
            }
            _ => return Err(Reject::Shape),
        }
    }

    // 3. Validate strip count, identical DAGs across copies, advance placement, and no stray defs.
    let mode = mode.ok_or(Reject::Shape)?;
    if !matches!(num_stores, 1..=MAX_STRIP) {
        return Err(Reject::Shape);
    }
    let s = num_stores;
    let scalar_strip = s as u8;
    let node_count = copies[0].node_count;
    if node_count == 0 || usize::from(copies[0].root_node) + 1 != usize::from(node_count) {
        return Err(Reject::Shape);
    }
    for copy in &copies[..s] {
        if !copy.done
            || copy.node_count != node_count
            || copy.root_node != copies[0].root_node
            || copy.nodes[..usize::from(node_count)] != copies[0].nodes[..usize::from(node_count)]
        {
            return Err(Reject::Shape);
        }
        // Every registered read stream must be loaded in every copy.
        for sid in 0..read_count {
            if !copy.load_seen[sid] {
                return Err(Reject::Shape);
            }
        }
    }

    let prev = advance_prev.ok_or(Reject::Shape)?;
    let last_store = copies[s - 1].store_ref;
    if advance <= last_store || advance_off != scalar_strip || advance_delta == 0 {
        return Err(Reject::Shape);
    }

    // Count ALU ops and detect ramp use.
    let mut alu_ops = 0_u8;
    let mut uses_ramp = false;
    for node in &copies[0].nodes[..usize::from(node_count)] {
        match node {
            Node::Un { .. } | Node::Bin { .. } | Node::ShiftImm { .. } => alu_ops += 1,
            Node::Ramp => uses_ramp = true,
            Node::Load(_) | Node::Uniform(_) => {}
        }
    }
    if uses_ramp && mode != ElemMode::W32 {
        return Err(Reject::Shape);
    }
    // Reject no-op in-place copies (`a[i] = a[i]`) and non-ramp 0-read fills.
    let write_first = write_first.ok_or(Reject::View)?;
    if read_count == 0 && !uses_ramp {
        return Err(Reject::Shape);
    }
    if alu_ops == 0 && !uses_ramp && read_count == 1 && read_firsts[0] == write_first {
        return Err(Reject::Shape);
    }

    // No unused/unrelated body definitions.
    for i in 0..table.len {
        match table.vals[i] {
            BodyVal::Idx { used: false, .. }
            | BodyVal::ScaledIdx { used: false, .. }
            | BodyVal::ElemAddr { used: false, .. }
            | BodyVal::Lane { used: false, .. } => return Err(Reject::Shape),
            _ => {}
        }
    }

    // Only optional terminal comparison(s) and NOPs may follow `advance` before `poll`.
    for raw in (advance.0 + 1)..poll.0 {
        let r = IrRef(raw);
        let ins = ir.ins(r);
        if ins.op() == IrOp::NOP {
            continue;
        }
        let is_term_cmp = guards[..num_guards].iter().any(|g| {
            matches!(
                *g,
                BodyGuard::Limit { r: gr, off, idx, .. }
                if gr == r && off == scalar_strip && idx == advance
            )
        });
        if !is_term_cmp {
            return Err(Reject::Shape);
        }
    }

    // `advance` may only be referenced by terminal comparison(s) after it and the single PHI.
    for r in ir.inst_refs() {
        if r == phi {
            continue;
        }
        let ins = ir.ins(r);
        let info = ins.op().info();
        let uses_adv = (info.op1 == Operand::Ref && ins.ref1() == advance)
            || (info.op2 == Operand::Ref && ins.ref2() == advance);
        if uses_adv {
            let is_term = r > advance
                && r < poll
                && guards[..num_guards].iter().any(|g| {
                    matches!(
                        *g,
                        BodyGuard::Limit { r: gr, off, idx, .. }
                        if gr == r && off == scalar_strip && idx == advance
                    )
                });
            if !is_term {
                return Err(Reject::Shape);
            }
        }
    }

    // 4. Exact pre-LOOP view graphs for write and all read streams + alias classification.
    let (write_view, mut earliest) = check_view_graph(ir, lp, left, write_first)?;
    let write = Stream {
        view: write_view,
        first: write_first,
    };
    let mut reads = [Stream::EMPTY; MAX_READS];
    let mut read_alias = [Alias::IdenticalInPlace; MAX_READS];
    for sid in 0..read_count {
        let rf = read_firsts[sid];
        let (rv, re) = check_view_graph(ir, lp, left, rf)?;
        if re < earliest {
            earliest = re;
        }
        let stream = Stream {
            view: rv,
            first: rf,
        };
        reads[sid] = stream;
        read_alias[sid] = classify_alias(ir, lp, stream, write);
    }

    // 5. Validate guard phases and view length matching.
    let mut limit: Option<IrRef> = None;
    let mut abc_single_len: Option<IrRef> = None;
    let mut abc_multi_len = false;
    let mut has_limit_guard = false;
    let mut pre_mask = 0_u8;
    let mut post_mask = 0_u8;
    let mut abc_mask = 0_u8;
    let mut pre_ok = true;
    let mut post_ok = true;
    let mut has_pre_only = false;
    let mut has_post_only = false;

    for &g in &guards[..num_guards] {
        match g {
            BodyGuard::Abc { r, off, len } => {
                if usize::from(off) >= s || r >= advance {
                    return Err(Reject::Guard);
                }
                let k = usize::from(off);
                let len_view = view_of_length(ir, lp, len).ok_or(Reject::Guard)?;
                // Verify `len_view` matches one of our streams and precedes that stream's access.
                let mut matched = false;
                if len_view == write.view {
                    if r >= copies[k].store_ref {
                        return Err(Reject::Guard);
                    }
                    matched = true;
                }
                for sid in 0..read_count {
                    if len_view == reads[sid].view {
                        if r >= copies[k].load_refs[sid] {
                            return Err(Reject::Guard);
                        }
                        matched = true;
                    }
                }
                if !matched {
                    return Err(Reject::Guard);
                }
                if len < earliest {
                    earliest = len;
                }
                match abc_single_len {
                    None => abc_single_len = Some(len),
                    Some(prev_len) if prev_len == len => {}
                    Some(_) => abc_multi_len = true,
                }
                if r < copies[k].first_mem_ref {
                    abc_mask |= 1 << off;
                }
            }
            BodyGuard::Limit { r, off, idx, lim } => {
                has_limit_guard = true;
                match limit {
                    None => limit = Some(lim),
                    Some(prev_lim) if prev_lim == lim => {}
                    Some(_) => return Err(Reject::Guard),
                }
                if off > scalar_strip {
                    return Err(Reject::Guard);
                }
                if off == 0 {
                    has_pre_only = true;
                    if r >= copies[0].first_mem_ref || r >= advance {
                        pre_ok = false;
                    } else {
                        pre_mask |= 1;
                    }
                } else if off == scalar_strip {
                    has_post_only = true;
                    if r <= advance || idx != advance {
                        post_ok = false;
                    } else {
                        post_mask |= 1 << off;
                    }
                } else {
                    let k = usize::from(off);
                    if r < copies[k].first_mem_ref && r < advance {
                        pre_mask |= 1 << off;
                    } else {
                        pre_ok = false;
                    }
                    if r > copies[k - 1].store_ref && r < copies[k].first_mem_ref && r < advance {
                        post_mask |= 1 << off;
                    } else {
                        post_ok = false;
                    }
                }
            }
        }
    }

    let full_pre = (1_u8 << scalar_strip) - 1;
    let full_post = full_pre << 1;

    let (limit, is_post_test) = if !has_limit_guard {
        if abc_mask != full_pre || abc_multi_len {
            return Err(Reject::Guard);
        }
        (abc_single_len.ok_or(Reject::Guard)?, false)
    } else {
        let valid_pre = pre_ok && !has_post_only && pre_mask == full_pre;
        let valid_post = post_ok && !has_pre_only && post_mask == full_post;
        if valid_pre && !valid_post {
            (limit.ok_or(Reject::Guard)?, false)
        } else if valid_post && !valid_pre {
            (limit.ok_or(Reject::Guard)?, true)
        } else {
            return Err(Reject::Guard);
        }
    };

    // Check preheader interval from earliest view load to LOOP.
    check_preheader(ir, earliest, lp, write.first, mode)?;

    // 6. Snapshot verification.
    check_snapshots(
        ir,
        lp,
        left,
        advance,
        last_store,
        poll,
        header,
        is_post_test,
        &guards[..num_guards],
    )?;

    // 7. Compute distinct views, span checks, and address count for the cost model.
    let mut distinct_views = 1_u32;
    let mut num_span_checks = 0_u32;
    for i in 0..read_count {
        if reads[i].view != write.view && (i == 0 || reads[i].view != reads[0].view) {
            distinct_views += 1;
        }
        if read_alias[i] == Alias::NeedsSpanCheck {
            num_span_checks += 1;
        }
    }
    let last_read_is_write = read_count > 0 && reads[read_count - 1].first == write.first;
    let addr_insns = (read_count as u32) + u32::from(!last_read_is_write);

    let mut plan = MapPlan {
        mode,
        advance,
        prev,
        left,
        write,
        reads,
        read_alias,
        read_count: read_count as u8,
        limit,
        delta: advance_delta,
        scalar_strip,
        uniforms,
        uniform_count: uniform_count as u8,
        nodes: copies[0].nodes,
        node_count,
        alu_ops,
        uses_ramp,
        threshold: 0,
    };
    let body_extra = if target == VectorTarget::Neon {
        addr_insns
    } else {
        // Scaled indexed loads/stores include the address calculation.
        schedule::map_copies(&plan, target)?
    };
    plan.threshold = price_map_ext(
        mode, scalar_strip, read_count as u8, alu_ops, index_adds, num_guards as u32,
        distinct_views, num_span_checks, uniform_count as u32, uses_ramp, body_extra, target,
    )?;
    Ok(plan)
}

/// Resolves a `W32` operand into `(copy_index, node_id)` if it is a lane value or current-copy
/// ramp index (`idx(k)` or `ScaledIdx(k)`). Returns `Ok(None)` for loop-invariant scalars.
#[allow(clippy::too_many_arguments)]
fn resolve_w32_operand(
    ir: &IrBuf,
    table: &mut BodyTable,
    copies: &mut [CopyInfo; MAX_STRIP],
    _uniforms: &mut [IrRef; MAX_UNIFORMS],
    _uniform_count: &mut usize,
    _register_uniform: impl Fn(&mut [IrRef; MAX_UNIFORMS], &mut usize, IrRef) -> Result<u8, Reject>,
    lp: IrRef,
    left: IrRef,
    cur_copy: usize,
    arg: IrRef,
) -> Result<Option<(u8, u8)>, Reject> {
    if cur_copy >= MAX_STRIP {
        return Err(Reject::Shape);
    }
    if let Some(BodyVal::Lane { copy, node, .. }) = table.get(arg) {
        if usize::from(copy) != cur_copy {
            return Err(Reject::Dependence);
        }
        table.mark_used(arg);
        return Ok(Some((copy, node)));
    }
    if let Some(off) = table.offset_of(left, arg) {
        if usize::from(off) != cur_copy {
            return Err(Reject::Dependence);
        }
        if arg != left {
            table.mark_used(arg);
        }
        let ramp = copies[cur_copy].get_or_push_ramp()?;
        return Ok(Some((cur_copy as u8, ramp)));
    }
    if let Some(BodyVal::ScaledIdx { off, .. }) = table.get(arg) {
        if usize::from(off) != cur_copy {
            return Err(Reject::Dependence);
        }
        table.mark_used(arg);
        let ramp = copies[cur_copy].get_or_push_ramp()?;
        let shifted = copies[cur_copy].push_node(Node::ShiftImm {
            op: VecShiftOp::Shl,
            a: ramp,
            amount: 2,
        })?;
        return Ok(Some((cur_copy as u8, shifted)));
    }
    if is_invariant_w32(ir, lp, left, arg) {
        return Ok(None);
    }
    Err(Reject::Dependence)
}

/// Matches a binary `W32` lane operation `(a, b)` where at least one operand is a lane value
/// or current-copy ramp and the other is either a lane value, current-copy ramp, or invariant.
#[allow(clippy::too_many_arguments)]
fn match_w32_bin(
    ir: &IrBuf,
    table: &mut BodyTable,
    copies: &mut [CopyInfo; MAX_STRIP],
    uniforms: &mut [IrRef; MAX_UNIFORMS],
    uniform_count: &mut usize,
    register_uniform: impl Fn(&mut [IrRef; MAX_UNIFORMS], &mut usize, IrRef) -> Result<u8, Reject> + Copy,
    lp: IrRef,
    left: IrRef,
    cur_copy: usize,
    bop: VecBinOp,
    a: IrRef,
    b: IrRef,
) -> Result<(u8, u8), Reject> {
    let ra = resolve_w32_operand(
        ir,
        table,
        copies,
        uniforms,
        uniform_count,
        register_uniform,
        lp,
        left,
        cur_copy,
        a,
    )?;
    let rb = resolve_w32_operand(
        ir,
        table,
        copies,
        uniforms,
        uniform_count,
        register_uniform,
        lp,
        left,
        cur_copy,
        b,
    )?;
    let (copy, na, nb) = match (ra, rb) {
        (Some((ca, na)), Some((cb, nb))) => {
            if ca != cb {
                return Err(Reject::Dependence);
            }
            (ca, na, nb)
        }
        (Some((ca, na)), None) => {
            let uidx = register_uniform(uniforms, uniform_count, b)?;
            let nb = copies[usize::from(ca)].get_or_push_uniform(uidx)?;
            (ca, na, nb)
        }
        (None, Some((cb, nb))) => {
            let uidx = register_uniform(uniforms, uniform_count, a)?;
            let na = copies[usize::from(cb)].get_or_push_uniform(uidx)?;
            (cb, na, nb)
        }
        (None, None) => return Err(Reject::Shape),
    };
    let node = copies[usize::from(copy)].push_node(Node::Bin {
        op: bop,
        a: na,
        b: nb,
    })?;
    Ok((copy, node))
}

/// Decodes a positive `KI64` constant in `1..=4`.
fn decode_pos_ki64(ir: &IrBuf, r: IrRef) -> Option<u8> {
    if !r.is_const() || ir.op(r) != IrOp::KI64 || ir.ty(r).base() != IrType::I64 {
        return None;
    }
    let val = ir.const_raw(r)? as i64;
    if (1..=MAX_STRIP as i64).contains(&val) {
        Some(val as u8)
    } else {
        None
    }
}

/// Decodes a `KI64` constant shift count in `0..=31`.
fn decode_shift_ki64(ir: &IrBuf, r: IrRef) -> Option<u8> {
    if !r.is_const() || ir.op(r) != IrOp::KI64 || ir.ty(r).base() != IrType::I64 {
        return None;
    }
    let val = ir.const_raw(r)? as i64;
    if (0..32).contains(&val) {
        Some(val as u8)
    } else {
        None
    }
}

/// Verifies `first = ADD.ptr(FLOAD(FLOAD(view, JsTaCell), BackingData), FLOAD(view, JsTaByteOffset))`
/// and returns `(view, earliest_view_def)`.
fn check_view_graph(
    ir: &IrBuf,
    lp: IrRef,
    left: IrRef,
    first: IrRef,
) -> Result<(IrRef, IrRef), Reject> {
    if first.is_const() || first >= lp {
        return Err(Reject::View);
    }
    let ins = ir.ins(first);
    if ins.op() != IrOp::ADD || ins.t.base() != IrType::PTR || ins.t.is_guard() {
        return Err(Reject::View);
    }
    let (data, off) = (ins.ref1(), ins.ref2());
    if data.is_const() || data >= lp || off.is_const() || off >= lp {
        return Err(Reject::View);
    }
    let data_ins = ir.ins(data);
    if data_ins.op() != IrOp::FLOAD
        || data_ins.op2 != Field::BackingData as u16
        || data_ins.t.base() != IrType::PTR
        || data_ins.t.is_guard()
    {
        return Err(Reject::View);
    }
    let cell = data_ins.ref1();
    if cell.is_const() || cell >= lp {
        return Err(Reject::View);
    }
    let cell_ins = ir.ins(cell);
    if cell_ins.op() != IrOp::FLOAD
        || cell_ins.op2 != Field::JsTaCell as u16
        || cell_ins.t.base() != IrType::PTR
        || cell_ins.t.is_guard()
    {
        return Err(Reject::View);
    }
    let view = cell_ins.ref1();
    if !is_invariant_ty(ir, lp, left, view, IrType::OBJ) {
        return Err(Reject::View);
    }
    let off_ins = ir.ins(off);
    if off_ins.op() != IrOp::FLOAD
        || off_ins.op2 != Field::JsTaByteOffset as u16
        || off_ins.ref1() != view
        || off_ins.t.base() != IrType::I64
        || off_ins.t.is_guard()
    {
        return Err(Reject::View);
    }
    // Cross-check against mem::element_view.
    if crate::opt::mem::element_view(ir, first) != Some(view) {
        return Err(Reject::View);
    }
    let earliest = cell.min(off).min(data).min(first);
    Ok((view, earliest))
}

/// Returns `view` if `len` is `FLOAD(view, JsTaLength)` before `lp`.
fn view_of_length(ir: &IrBuf, lp: IrRef, len: IrRef) -> Option<IrRef> {
    if len.is_const() || len >= lp {
        return None;
    }
    let ins = ir.ins(len);
    (ins.op() == IrOp::FLOAD
        && ins.op2 == Field::JsTaLength as u16
        && ins.t.base() == IrType::I64
        && !ins.t.is_guard())
    .then(|| ins.ref1())
}

/// Rejects calls, GC points, barriers, atomics, or stores other than matched element stores
/// into `write_first` between `earliest` and `lp`.
fn check_preheader(
    ir: &IrBuf,
    earliest: IrRef,
    lp: IrRef,
    write_first: IrRef,
    mode: ElemMode,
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
                if ins.t.is_guard() {
                    return Err(Reject::Dependence);
                }
                let val_ty = ir.ty(ins.ref2()).base();
                let p = ins.ref1();
                if p.is_const() || ir.ty(p).is_guard() {
                    return Err(Reject::Dependence);
                }
                let ok = match mode {
                    ElemMode::F64 => {
                        val_ty == IrType::FLT
                            && ir.op(p) == IrOp::AREF
                            && ir.ins(p).ref1() == write_first
                    }
                    ElemMode::W32 => {
                        matches!(val_ty, IrType::I32 | IrType::U32)
                            && ir.op(p) == IrOp::ADD
                            && (ir.ins(p).ref1() == write_first
                                || ir.ins(p).ref2() == write_first)
                    }
                };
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

/// Verifies `POLL`, optional terminal post-test, and earlier body guard snapshots.
#[allow(clippy::too_many_arguments)]
fn check_snapshots(
    ir: &IrBuf,
    lp: IrRef,
    left: IrRef,
    advance: IrRef,
    last_store: IrRef,
    poll: IrRef,
    header: u32,
    is_post_test: bool,
    guards: &[BodyGuard],
) -> Result<(), Reject> {
    let mut budget = 0_usize;

    let poll_snap_id = ir.snapshot_at(poll).ok_or(Reject::Snapshot)?;
    let poll_snap = ir.snaps()[poll_snap_id as usize];
    if poll_snap.pc != header
        || poll_snap.depth != 0
        || poll_snap.flags != 0
        || poll_snap.ins <= last_store
    {
        return Err(Reject::Snapshot);
    }
    let mut saw_advance = false;
    for (_, entry) in crate::ir::snap::records(ir.snap_entries(poll_snap_id)) {
        budget += 1;
        if budget > MAX_SNAP_ENTRIES {
            return Err(Reject::Snapshot);
        }
        let flags = entry.flags();
        if flags & !(SnapEntry::NORESTORE | SnapEntry::I32) != 0 {
            return Err(Reject::Snapshot);
        }
        let val = entry.value();
        if val == advance {
            if entry.is_norestore() {
                return Err(Reject::Snapshot);
            }
            saw_advance = true;
        } else if !is_invariant(lp, left, val) {
            return Err(Reject::Snapshot);
        }
    }
    if !saw_advance {
        return Err(Reject::Snapshot);
    }

    let mut last_checked_earlier: Option<u32> = None;
    for &g in guards {
        let gr = match g {
            BodyGuard::Limit { r, .. } | BodyGuard::Abc { r, .. } => r,
        };
        let snap_id = ir.snapshot_at(gr).ok_or(Reject::Snapshot)?;
        let snap = ir.snaps()[snap_id as usize];

        if gr > advance {
            if !is_post_test
                || snap_id == poll_snap_id
                || snap.depth != 0
                || snap.flags & !SNAP_BRANCH != 0
                || snap.ins <= last_store
            {
                return Err(Reject::Snapshot);
            }
            for (_, entry) in crate::ir::snap::records(ir.snap_entries(snap_id)) {
                budget += 1;
                if budget > MAX_SNAP_ENTRIES {
                    return Err(Reject::Snapshot);
                }
                let flags = entry.flags();
                if flags & !(SnapEntry::NORESTORE | SnapEntry::I32) != 0 {
                    return Err(Reject::Snapshot);
                }
                let val = entry.value();
                if val == advance {
                    if entry.is_norestore() {
                        return Err(Reject::Snapshot);
                    }
                } else if !is_invariant(lp, left, val) {
                    return Err(Reject::Snapshot);
                }
            }
        } else {
            if snap_id == poll_snap_id || snap.depth != 0 || snap.is_sync() {
                return Err(Reject::Snapshot);
            }
            if last_checked_earlier == Some(snap_id) {
                continue;
            }
            last_checked_earlier = Some(snap_id);
            for (_, entry) in crate::ir::snap::records(ir.snap_entries(snap_id)) {
                budget += 1;
                if budget > MAX_SNAP_ENTRIES {
                    return Err(Reject::Snapshot);
                }
                let flags = entry.flags();
                if flags & !(SnapEntry::NORESTORE | SnapEntry::I32) != 0 {
                    return Err(Reject::Snapshot);
                }
                if entry.value() == advance {
                    return Err(Reject::Snapshot);
                }
            }
        }
    }

    for (id, snap) in ir.snaps().iter().enumerate() {
        if snap.ins <= lp {
            continue;
        }
        if snap.depth != 0 || snap.is_sync() {
            return Err(Reject::Snapshot);
        }
        let id = id as u32;
        if id == poll_snap_id {
            continue;
        }
        for (_, entry) in crate::ir::snap::records(ir.snap_entries(id)) {
            budget += 1;
            if budget > MAX_SNAP_ENTRIES {
                return Err(Reject::Snapshot);
            }
            if entry.flags() & !(SnapEntry::NORESTORE | SnapEntry::I32) != 0 {
                return Err(Reject::Snapshot);
            }
            if snap.ins <= advance && entry.value() == advance {
                return Err(Reject::Snapshot);
            }
        }
    }

    Ok(())
}

/// Prices vector steady state and one-time setup (including multi-view checks, span checks,
/// uniform broadcasts, and ramp setup) against `4/S` scalar strips.
#[allow(clippy::too_many_arguments)]
pub(crate) fn price_map_ext(
    mode: ElemMode,
    scalar_strip: u8,
    read_count: u8,
    alu_ops: u8,
    index_adds: u32,
    body_guards: u32,
    distinct_views: u32,
    num_span_checks: u32,
    uniform_count: u32,
    uses_ramp: bool,
    body_extra: u32,
    target: VectorTarget,
) -> Result<u32, Reject> {
    let per_elem = u32::from(read_count) + 1 + u32::from(alu_ops);
    let strip_overhead = index_adds + 2 * body_guards + 2;
    let scalar_4 = 4 * per_elem + (4 * strip_overhead) / u32::from(scalar_strip);
    let ic = match mode {
        ElemMode::F64 => 2,
        ElemMode::W32 => 1,
    };
    let vec_4 = ic * per_elem + body_extra + u32::from(uses_ramp) + 6;
    if scalar_4 <= vec_4 {
        return Err(Reject::Cost);
    }
    let gain = scalar_4 - vec_4;
    if gain * 5 < scalar_4 {
        return Err(Reject::Cost);
    }
    let x64 = target != VectorTarget::Neon;
    let view_setup = if x64 {
        10 + 12 * distinct_views
    } else if distinct_views == 1 {
        24
    } else {
        8 + 15 * distinct_views
    };
    let span_setup = if num_span_checks > 0 {
        if x64 { 3 + 7 * num_span_checks } else { 1 + 5 * num_span_checks }
    } else {
        0
    };
    let ramp_setup = if !uses_ramp { 0 } else if x64 { 11 } else { 9 };
    let broadcasts = uniform_count * if x64 && mode == ElemMode::W32 { 2 } else { 1 };
    let c_setup = view_setup + span_setup + broadcasts + ramp_setup;
    let chunks = c_setup.div_ceil(gain);
    let threshold = (4 * chunks).max(8);
    if !x64 && threshold > 4095 {
        return Err(Reject::Cost);
    }
    // NEON instructions are fixed-width. Estimate five bytes per instruction
    // for the mixture of legacy SSE, indexed memory and local branches.
    let extra_bytes = if x64 {
        (c_setup + vec_4) * 5
    } else {
        (8 + 15 * distinct_views + span_setup + broadcasts + ramp_setup + vec_4) * 4
    };
    if extra_bytes > MAX_EXTRA_BYTES {
        return Err(Reject::Cost);
    }
    Ok(threshold)
}

/// Convenience wrapper for single-view in-place `F64` pricing (used in unit tests).
#[cfg(test)]
pub(crate) fn price_map(
    scalar_strip: u8,
    op_count: u8,
    index_adds: u32,
    body_guards: u32,
    has_uniform: bool,
) -> Result<u32, Reject> {
    price_map_ext(
        ElemMode::F64,
        scalar_strip,
        1,
        op_count,
        index_adds,
        body_guards,
        1,
        0,
        u32::from(has_uniform),
        false,
        1,
        VectorTarget::Neon,
    )
}

#[cfg(test)]
mod tests;
