//! Read-only late planner for counted, in-place `Float64Array` maps on AArch64.
//!
//! Runs at [`crate::asm::assemble`] on the final scalar IR (before register fields are
//! written), matching one private `Float64Array` view, one raw `i64` induction variable,
//! identical 1–4-op `f64` lane chains over strip size `S in {1, 2, 4}`, complete pre-test
//! or post-test loop bounds, and clean `POLL`/terminal snapshots. No IR mutation occurs;
//! rejection leaves the scalar trace untouched.

use crate::ir::ops::{XLOAD_ATOMIC, XLOAD_WIDTH};
use crate::ir::snap::{SNAP_BRANCH, SnapEntry};
use crate::ir::{Field, IrBuf, IrOp, IrRef, IrType, Operand, RID_SINK, RID_SUNK};

/// Maximum non-`NOP` instructions scanned in a loop body.
const MAX_BODY_INS: usize = 96;
/// Maximum snapshot map entries examined across body snapshots.
const MAX_SNAP_ENTRIES: usize = 256;
/// Maximum extra machine-code bytes allowed for the vector macro.
const MAX_EXTRA_BYTES: u32 = 256;
/// Maximum lane arithmetic steps per copy.
const MAX_CHAIN: usize = 4;
/// Maximum scalar strip copies supported in one body.
const MAX_STRIP: usize = 4;

/// Why a candidate loop trace was not vectorized.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reject {
    /// Loop shape, PHI count/type, chain structure, or instruction budget did not match.
    Shape,
    /// Body guard set, phase, or comparison form was not implied by the vector bounds.
    Guard,
    /// Element address did not come from the exact `Float64Array` field graph.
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

/// Outcome recorded for optional listing diagnostics when `X2_JIT_VEC` is active.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VectorStatus {
    /// Vector loop macro emitted at `advance`.
    Emitted {
        /// Scalar strip count (`1`, `2`, or `4`).
        scalar_strip: u8,
        /// Number of lane arithmetic steps (`1..=4`).
        op_count: u8,
        /// Minimum remaining elements required to enter the vector loop.
        threshold: u32,
    },
    /// Rejected during planning or preflight register-pressure check.
    Rejected(Reject),
}

/// Supported lane floating-point operation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VecOp {
    Fadd,
    Fsub,
    Fmul,
}

/// Right-hand operand source of a lane step (before `swap`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rhs {
    /// Both operands are the current lane value (`x op x`).
    SelfLane,
    /// The other operand is the single broadcast invariant `uniform`.
    Uniform,
}

/// One arithmetic step in the matched `f64` lane chain.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Step {
    pub op: VecOp,
    pub rhs: Rhs,
    /// True when `uniform` is the left operand (`uniform op lane`), preserving exact NaN
    /// propagation and noncommutative `fsub` order.
    pub swap: bool,
}

/// Immutable plan for expanding `advance = ADD(prev, delta)` into a bounded NEON map loop.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MapPlan {
    /// The terminal scalar index update (`ADD.i64(prev, delta)`) expanded at codegen.
    pub advance: IrRef,
    /// Non-constant operand of `advance`.
    pub prev: IrRef,
    /// Pre-`LOOP` left operand of the single `I64` `PHI`.
    pub left: IrRef,
    /// Invariant `Float64Array` view object (`OBJ`).
    pub view: IrRef,
    /// Invariant `ADD.ptr(FLOAD(FLOAD(view, JsTaCell), BackingData), FLOAD(view, JsTaByteOffset))`.
    pub first: IrRef,
    /// Invariant `I64` upper bound (`n`, may be `KI64`).
    pub limit: IrRef,
    /// Literal positive increment of `advance` (`1..=4`).
    pub delta: u8,
    /// Scalar strip count already present in the trace body (`1`, `2`, or `4`).
    pub scalar_strip: u8,
    /// Single invariant `FLT` scalar broadcast into `qK` (may be `KFLT`).
    pub uniform: Option<IrRef>,
    /// Matched lane arithmetic steps (`ops[..op_count]`).
    pub ops: [Step; MAX_CHAIN],
    /// Number of valid steps in `ops` (`1..=4`).
    pub op_count: u8,
    /// Minimum remaining elements `n - j` required to enter the vector loop (multiple of 4).
    pub threshold: u32,
}

impl MapPlan {
    /// Enumerates the extra operands that `advance`'s vector lowering reads, so register
    /// use indexing and weights account for them.
    #[inline]
    pub fn extra_uses(&self, r: IrRef, mut f: impl FnMut(IrRef)) {
        if r == self.advance {
            f(self.view);
            f(self.first);
            f(self.limit);
            if let Some(u) = self.uniform {
                f(u);
            }
        }
    }
}

/// Per-instruction classification within the scanned loop body.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BodyVal {
    Idx { off: u8, used: bool },
    Aref { off: u8, used: bool },
    Lane { copy: u8, consumed: bool },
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
                BodyVal::Idx { used, .. } | BodyVal::Aref { used, .. } => *used = true,
                BodyVal::Lane { consumed, .. } => *consumed = true,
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
    load_ref: IrRef,
    store_ref: IrRef,
    ops: [Step; MAX_CHAIN],
    op_count: u8,
    open: bool,
    done: bool,
    cur_val: IrRef,
}

impl CopyInfo {
    const EMPTY: Self = Self {
        load_ref: IrRef(0),
        store_ref: IrRef(0),
        ops: [Step {
            op: VecOp::Fadd,
            rhs: Rhs::SelfLane,
            swap: false,
        }; MAX_CHAIN],
        op_count: 0,
        open: false,
        done: false,
        cur_val: IrRef(0),
    };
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

/// Attempts to build a read-only vectorization plan for the counted `Float64Array` loop in `ir`
/// whose `LOOP` sits at `lp` and whose loop header bytecode PC is `header`.
pub(crate) fn plan_map(ir: &IrBuf, lp: IrRef, header: u32) -> Result<MapPlan, Reject> {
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
            _ if poll.is_some() => {
                // Nothing except NOPs and the single PHI may follow POLL.
                return Err(Reject::Shape);
            }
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
    let mut num_loads = 0_usize;
    let mut num_stores = 0_usize;
    let mut first: Option<IrRef> = None;
    let mut uniform: Option<IrRef> = None;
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

        // Non-guard body instructions.
        match op {
            IrOp::ADD if ins.t.base() == IrType::I64 => {
                let (a, b) = (ins.ref1(), ins.ref2());
                let (base, k_ref) = if let Some(k) = decode_pos_ki64(ir, b) {
                    (a, k)
                } else if let Some(k) = decode_pos_ki64(ir, a) {
                    (b, k)
                } else {
                    return Err(Reject::Shape);
                };
                if base == advance {
                    return Err(Reject::Shape);
                }
                let base_off = table.offset_of(left, base).ok_or(Reject::Shape)?;
                let new_off = base_off.checked_add(k_ref).ok_or(Reject::Shape)?;
                if usize::from(new_off) > MAX_STRIP {
                    return Err(Reject::Shape);
                }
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
            }
            IrOp::AREF if ins.t.base() == IrType::PTR => {
                let (base, idx) = (ins.ref1(), ins.ref2());
                if !is_invariant_ty(ir, lp, left, base, IrType::PTR) || idx == advance {
                    return Err(Reject::View);
                }
                match first {
                    None => first = Some(base),
                    Some(prev_first) if prev_first == base => {}
                    Some(_) => return Err(Reject::View),
                }
                let off = table.offset_of(left, idx).ok_or(Reject::Dependence)?;
                if usize::from(off) >= MAX_STRIP {
                    return Err(Reject::Dependence);
                }
                if idx != left {
                    table.mark_used(idx);
                }
                table.push(r, BodyVal::Aref { off, used: false })?;
            }
            IrOp::XLOAD => {
                if ins.t.base() != IrType::FLT || ins.op2 != XLOAD_WIDTH {
                    return Err(Reject::View);
                }
                let ptr = ins.ref1();
                let BodyVal::Aref { off, .. } = table.get(ptr).ok_or(Reject::View)? else {
                    return Err(Reject::View);
                };
                if usize::from(off) != num_loads || num_loads >= MAX_STRIP {
                    return Err(Reject::Dependence);
                }
                table.mark_used(ptr);
                copies[num_loads] = CopyInfo {
                    load_ref: r,
                    store_ref: IrRef(0),
                    ops: CopyInfo::EMPTY.ops,
                    op_count: 0,
                    open: true,
                    done: false,
                    cur_val: r,
                };
                let copy = num_loads as u8;
                num_loads += 1;
                table.push(
                    r,
                    BodyVal::Lane {
                        copy,
                        consumed: false,
                    },
                )?;
            }
            IrOp::ADD | IrOp::SUB | IrOp::MUL if ins.t.base() == IrType::FLT => {
                let vec_op = match op {
                    IrOp::ADD => VecOp::Fadd,
                    IrOp::SUB => VecOp::Fsub,
                    IrOp::MUL => VecOp::Fmul,
                    _ => unreachable!(),
                };
                let (a, b) = (ins.ref1(), ins.ref2());
                let (copy, consumed_ref, step) = if a == b {
                    let Some(BodyVal::Lane {
                        copy,
                        consumed: false,
                    }) = table.get(a)
                    else {
                        return Err(Reject::Dependence);
                    };
                    if !copies[usize::from(copy)].open || copies[usize::from(copy)].cur_val != a {
                        return Err(Reject::Dependence);
                    }
                    (
                        copy,
                        a,
                        Step {
                            op: vec_op,
                            rhs: Rhs::SelfLane,
                            swap: false,
                        },
                    )
                } else if let Some(BodyVal::Lane {
                    copy,
                    consumed: false,
                }) = table.get(a)
                {
                    if !copies[usize::from(copy)].open || copies[usize::from(copy)].cur_val != a {
                        return Err(Reject::Dependence);
                    }
                    if !is_invariant_ty(ir, lp, left, b, IrType::FLT) {
                        return Err(Reject::Dependence);
                    }
                    match uniform {
                        None => uniform = Some(b),
                        Some(u) if u == b => {}
                        Some(_) => return Err(Reject::Shape),
                    }
                    (
                        copy,
                        a,
                        Step {
                            op: vec_op,
                            rhs: Rhs::Uniform,
                            swap: false,
                        },
                    )
                } else if let Some(BodyVal::Lane {
                    copy,
                    consumed: false,
                }) = table.get(b)
                {
                    if !copies[usize::from(copy)].open || copies[usize::from(copy)].cur_val != b {
                        return Err(Reject::Dependence);
                    }
                    if !is_invariant_ty(ir, lp, left, a, IrType::FLT) {
                        return Err(Reject::Dependence);
                    }
                    match uniform {
                        None => uniform = Some(a),
                        Some(u) if u == a => {}
                        Some(_) => return Err(Reject::Shape),
                    }
                    (
                        copy,
                        b,
                        Step {
                            op: vec_op,
                            rhs: Rhs::Uniform,
                            swap: true,
                        },
                    )
                } else {
                    return Err(Reject::Shape);
                };

                let slot = &mut copies[usize::from(copy)];
                if usize::from(slot.op_count) >= MAX_CHAIN {
                    return Err(Reject::Shape);
                }
                table.mark_used(consumed_ref);
                slot.ops[usize::from(slot.op_count)] = step;
                slot.op_count += 1;
                slot.cur_val = r;
                table.push(
                    r,
                    BodyVal::Lane {
                        copy,
                        consumed: false,
                    },
                )?;
            }
            IrOp::XSTORE => {
                let (ptr, val) = (ins.ref1(), ins.ref2());
                let BodyVal::Aref { off, .. } = table.get(ptr).ok_or(Reject::View)? else {
                    return Err(Reject::View);
                };
                let k = usize::from(off);
                if k != num_stores || k >= num_loads || !copies[k].open || copies[k].done {
                    return Err(Reject::Dependence);
                }
                if val != copies[k].cur_val
                    || copies[k].op_count == 0
                    || ir.ty(val).base() != IrType::FLT
                {
                    return Err(Reject::Shape);
                }
                table.mark_used(ptr);
                table.mark_used(val);
                copies[k].open = false;
                copies[k].done = true;
                copies[k].store_ref = r;
                num_stores += 1;
                table.push(r, BodyVal::Effect)?;
            }
            op if op.is_memory_store() || op.info().side_effect() => {
                return Err(Reject::Dependence);
            }
            _ => return Err(Reject::Shape),
        }
    }

    // 3. Validate strip count, identical chains, advance placement, and no stray body defs.
    if num_loads != num_stores || !matches!(num_loads, 1 | 2 | 4) {
        return Err(Reject::Shape);
    }
    let s = num_loads;
    let scalar_strip = s as u8;
    let op_count = copies[0].op_count;
    if op_count == 0 {
        return Err(Reject::Shape);
    }
    for copy in &copies[..s] {
        if !copy.done || copy.op_count != op_count || copy.ops[..usize::from(op_count)] != copies[0].ops[..usize::from(op_count)] {
            return Err(Reject::Shape);
        }
    }
    let prev = advance_prev.ok_or(Reject::Shape)?;
    let last_store = copies[s - 1].store_ref;
    if advance <= last_store || advance_off != scalar_strip || advance_delta == 0 {
        return Err(Reject::Shape);
    }

    // No unused/unrelated body definitions.
    for i in 0..table.len {
        match table.vals[i] {
            BodyVal::Idx { used: false, .. }
            | BodyVal::Aref { used: false, .. }
            | BodyVal::Lane {
                consumed: false, ..
            } => return Err(Reject::Shape),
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
            matches!(*g, BodyGuard::Limit { r: gr, off, idx, .. } if gr == r && off == scalar_strip && idx == advance)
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
                    matches!(*g, BodyGuard::Limit { r: gr, off, idx, .. } if gr == r && off == scalar_strip && idx == advance)
                });
            if !is_term {
                return Err(Reject::Shape);
            }
        }
    }

    // 4. Exact pre-LOOP Float64Array view graph and preheader effect check.
    let first = first.ok_or(Reject::View)?;
    let (view, earliest) = check_view_graph(ir, lp, left, first)?;

    // 5. Validate guard phases and view length matching.
    let mut limit: Option<IrRef> = None;
    let mut abc_len: Option<IrRef> = None;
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
                if usize::from(off) >= s {
                    return Err(Reject::Guard);
                }
                // ABC must precede the corresponding load/store and `advance`.
                if r >= copies[usize::from(off)].load_ref || r >= advance {
                    return Err(Reject::Guard);
                }
                check_view_length(ir, lp, view, len)?;
                match abc_len {
                    None => abc_len = Some(len),
                    Some(prev_len) if prev_len == len => {}
                    Some(_) => return Err(Reject::Guard),
                }
                abc_mask |= 1 << off;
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
                    if r >= copies[0].load_ref || r >= advance {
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
                    // For 0 < k < S:
                    // - as a pre-test for copy k, must be < load_ref[k] (and < advance).
                    // - as a post-test for copy k-1, must be > store_ref[k-1] and < load_ref[k].
                    if r < copies[k].load_ref && r < advance {
                        pre_mask |= 1 << off;
                    } else {
                        pre_ok = false;
                    }
                    if r > copies[k - 1].store_ref && r < copies[k].load_ref && r < advance {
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
        if abc_mask != full_pre {
            return Err(Reject::Guard);
        }
        (abc_len.ok_or(Reject::Guard)?, false)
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

    // Check preheader interval from earliest view load (including abc_len if used) to LOOP.
    let earliest = match abc_len {
        Some(len) if len < earliest => len,
        _ => earliest,
    };
    check_preheader(ir, earliest, lp, first)?;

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

    // 7. Cost model.
    let threshold = price_map(
        scalar_strip,
        op_count,
        index_adds,
        num_guards as u32,
        uniform.is_some(),
    )?;

    Ok(MapPlan {
        advance,
        prev,
        left,
        view,
        first,
        limit,
        delta: advance_delta,
        scalar_strip,
        uniform,
        ops: copies[0].ops,
        op_count,
        threshold,
    })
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

/// Verifies `len = FLOAD(view, JsTaLength)` before `lp`.
fn check_view_length(ir: &IrBuf, lp: IrRef, view: IrRef, len: IrRef) -> Result<(), Reject> {
    if len.is_const() || len >= lp {
        return Err(Reject::Guard);
    }
    let ins = ir.ins(len);
    if ins.op() == IrOp::FLOAD
        && ins.op2 == Field::JsTaLength as u16
        && ins.ref1() == view
        && ins.t.base() == IrType::I64
        && !ins.t.is_guard()
    {
        Ok(())
    } else {
        Err(Reject::Guard)
    }
}

/// Rejects calls, GC points, barriers, atomics, or stores other than matched `Float64Array`
/// element stores between `earliest` and `lp`.
fn check_preheader(
    ir: &IrBuf,
    earliest: IrRef,
    lp: IrRef,
    first: IrRef,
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
                if ins.t.is_guard() || ir.ty(ins.ref2()).base() != IrType::FLT {
                    return Err(Reject::Dependence);
                }
                let p = ins.ref1();
                if p.is_const()
                    || ir.op(p) != IrOp::AREF
                    || ir.ins(p).ref1() != first
                    || ir.ty(p).is_guard()
                {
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
                    IrOp::OBAR | IrOp::ABAR | IrOp::PROF | IrOp::POLL | IrOp::RENAME | IrOp::LOOP | IrOp::PHI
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

    // 1. POLL snapshot.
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

    // 2. Check all guards' covering snapshots (both terminal post-test and earlier guards).
    let mut last_checked_earlier: Option<u32> = None;
    for &g in guards {
        let gr = match g {
            BodyGuard::Limit { r, .. } | BodyGuard::Abc { r, .. } => r,
        };
        let snap_id = ir.snapshot_at(gr).ok_or(Reject::Snapshot)?;
        let snap = ir.snaps()[snap_id as usize];

        if gr > advance {
            // Optional terminal post-test guard.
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
            // Earlier body guard: retains its own scalar snapshot, must not alias POLL's
            // snapshot, must not reference `advance`, and must have no deferred/sunk/frame state.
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

    // 3. Reject any hidden deferred store, sunk recipe, or frame marker on any snapshot
    // inside the repeated region (even if not directly covering a guard).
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

/// Prices vector steady state and one-time setup against `4/S` scalar strips.
pub(crate) fn price_map(
    scalar_strip: u8,
    op_count: u8,
    index_adds: u32,
    body_guards: u32,
    has_uniform: bool,
) -> Result<u32, Reject> {
    let strips_per_4 = 4 / u32::from(scalar_strip);
    let m = u32::from(op_count);
    let scalar_4 = 4 * (2 + m) + strips_per_4 * (index_adds + 2 * body_guards + 2);
    let vec_4 = 2 * (2 + m) + 7;
    if scalar_4 <= vec_4 {
        return Err(Reject::Cost);
    }
    let gain = scalar_4 - vec_4;
    // Require >= 20% fewer estimated instructions: gain / scalar_4 >= 1/5.
    if gain * 5 < scalar_4 {
        return Err(Reject::Cost);
    }
    let dup = u32::from(has_uniform);
    let c_setup = 24 + dup;
    let chunks = c_setup.div_ceil(gain);
    let threshold = (4 * chunks).max(8);
    if threshold > 4095 {
        return Err(Reject::Cost);
    }
    let extra_insns = 23 + dup + 11 + 2 * m;
    if extra_insns * 4 > MAX_EXTRA_BYTES {
        return Err(Reject::Cost);
    }
    Ok(threshold)
}

#[cfg(test)]
mod tests;
