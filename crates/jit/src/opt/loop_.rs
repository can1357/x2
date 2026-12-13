//! Loop optimisation by copy-substitution (LuaJIT `lj_opt_loop.c`, jit-study.md §1.6,
//! ADR 0062).
//!
//! The recorder leaves one iteration of the loop: its instructions, then the loop snapshot
//! (the state back at the header). [`optimize`] turns that into a loop:
//!
//! 1. `LOOP` is appended after the loop snapshot (the last one); the recorded instructions
//!    become the **pre-roll**. Snapshot 0 must cover the first instruction.
//! 2. Every recorded instruction is re-emitted with its operands substituted (the
//!    substitution table maps each pre-roll ref to its value in the next iteration) through
//!    the FOLD/CSE pipeline ([`Opt`]), forming the **loop body**. Instructions whose operands
//!    do not change are loop-invariant and stay in the pre-roll alone; invariant guards and
//!    loads CSE against the pre-roll, so they are hoisted out of the loop. Preheader range
//!    guards also replace the repeated index checks of bounded counters (`i + c` and, counting
//!    up, `k * i + c`, under `i < n`, `i <= n` or `i != n` after `i <= n`), and one preheader
//!    guard on the limit lets the body compute the counter's affine arithmetic unchecked
//!    (`narrow::bound_affine`). When element stores through other typed-array views keep the
//!    body from forwarding a load of a loop-invariant element, the loop is copied again after
//!    preheader guards that the views' bytes are apart (`mem::views_apart`). A `CONV int.i64`
//!    of exact int arithmetic (checked, plain, a bound or a choice) is copied as `i64`
//!    arithmetic of converted operands ([`widen`]), an integer `MIN`/`MAX` tree combines its
//!    leaves that depend on what an earlier iteration stored last ([`reassociate`]), and a
//!    body snapshot no copied instruction can exit through gives
//!    way to the next one ([`drop_exitless`]). Each recorded
//!    snapshot is copied with substituted refs, completed by the loop snapshot's entries for
//!    the slots it does not list (LuaJIT `loop_subst_snap`); after the first `CALLG` the frame
//!    in memory is current and nothing is merged.
//! 3. `SLOAD`s read the slot's value at the end of the pre-roll (the loop snapshot's entry,
//!    LuaJIT's `fwd_sload`), adapted between `val` and typed with `BOX`/`UNBOX`. An `SLOAD`
//!    after a `CALLG`, or of a slot the loop snapshot does not list when a `CALLG` may have
//!    changed it, loads again.
//! 4. The body ends with a copy of the loop snapshot and the loop's `POLL`.
//! 5. Loop-carried values get `PHI`s below the body: candidates are collected while copying,
//!    redundant ones (invariants, values whose next-iteration copy is never used) are
//!    eliminated in LuaJIT's five passes (`loop_emit_phi`).
//! 6. Aim to fit the carried values in registers ([`Carried`]): the assembler gives a
//!    `PHI` a register while two are free, then copies independent values between spill
//!    slots on the back edge (`asm::phi`). If the remaining `PHI`s exceed that target,
//!    the loads whose forwarding to the previous iteration's store made the most
//!    of them (the value and what is derived from it: its unboxed view, addresses into it,
//!    fields loaded through it) are copied as loads instead, reading the memory the store
//!    wrote, and the body is copied again; at most [`CAP_ROUNDS`] times. Floats none of
//!    which is carried into another are exempt: their spill copies need no shuffling.
//!
//! A loop-carried value whose type changes around the loop (a slot loaded as `int` that holds
//! a `float` at the back edge, a bool that flips) is a type instability (LuaJIT
//! `LJ_TRERR_TYPEINS`): Python has no implicit int/float representation change, so it is not
//! patched with a conversion. A body guard that can never hold (`LJ_TRERR_GFAIL`), too many
//! `PHI`s or inlined frames also fail. On failure the IR and snapshots are restored to what
//! the recorder left (`loop_undo`), and the trace stays a plain one that exits to the header.

use abi::FRAME_HEADER_SLOTS;
use compiler::LiveSets;

use crate::helpers::UNBOX_WIDE;
use crate::ir::ops::conv_mode;
use crate::ir::{
    Field, IrBuf, IrError, IrIns, IrOp, IrRef, IrType, OpClass, Operand, REF_BIAS, RangeBound, SnapEntry,
    SnapShot,
};
use crate::opt::mem::{self, Loc};
use crate::opt::narrow::{self, Induction};
use crate::opt::{Folded, Opt};

/// Most `PHI`s a loop may have (LuaJIT `LJ_MAX_PHI`).
pub const MAX_PHI: usize = 64;

/// Times a loop body is copied again with more loads left unforwarded ([`Carried`]).
const CAP_ROUNDS: usize = 3;

/// How many loop-carried values of each register class a loop may keep (module docs, 6).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Carried {
    /// Values in general-purpose registers (everything but floats).
    pub gpr: usize,
    /// Float values.
    pub fpr: usize,
}

impl Carried {
    /// No cap but [`MAX_PHI`].
    pub const UNLIMITED: Self = Self {
        gpr: MAX_PHI,
        fpr: MAX_PHI,
    };

    /// What the host's backend carries in registers: one less than it can allocate of each
    /// class (the assembler gives a `PHI` a register while two are free).
    #[cfg(target_arch = "x86_64")]
    pub const HOST: Self = Self {
        gpr: crate::target::x64::ALLOCATABLE_GPRS.len() as usize - 1,
        fpr: crate::target::x64::ALLOCATABLE_FPRS.len() as usize - 1,
    };
    /// What the host's backend carries in registers: one less than it can allocate of each
    /// class (the assembler gives a `PHI` a register while two are free).
    #[cfg(target_arch = "aarch64")]
    pub const HOST: Self = Self {
        gpr: crate::target::arm64::ALLOCATABLE_GPRS.len() as usize - 1,
        fpr: crate::target::arm64::ALLOCATABLE_FPRS.len() as usize - 1,
    };
    /// No backend for this host: no cap.
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    pub const HOST: Self = Self::UNLIMITED;
}

/// Why a loop could not be optimised; the trace is left unchanged.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum LoopError {
    /// The trace is not one recorded iteration: snapshot 0 must cover the first instruction
    /// and the last snapshot (the loop snapshot) must follow the last instruction.
    NotALoop,
    /// A loop-carried value changes its type around the loop (LuaJIT `LJ_TRERR_TYPEINS`).
    TypeInstability,
    /// A guard of the body can never hold (LuaJIT `LJ_TRERR_GFAIL`).
    GuardFails,
    /// More than [`MAX_PHI`] loop-carried values (LuaJIT `LJ_TRERR_PHIOV`).
    TooManyPhis,
    /// The loop snapshot has inlined frames (the loop closes in the loop frame).
    Frames,
    /// An unbox of a carried box of an allocation was taken as the carried allocation, but
    /// the body does not box the allocation's copy.
    CarriedBox,
    /// A missing fixed entry might be an old backedge binding discarded by GC.
    UnprovenLocal,
    /// The IR buffer is full.
    Full,
    /// A guard the recorder emitted on speculation ([`optimize_watching`]) is not loop
    /// invariant.
    Speculation,
}

impl LoopError {
    /// The abort text of the error.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::NotALoop => "not a loop",
            Self::TypeInstability => "type instability",
            Self::GuardFails => "guard always fails",
            Self::TooManyPhis => "too many PHIs",
            Self::Frames => "inlined frames",
            Self::CarriedBox => "carried box",
            Self::UnprovenLocal => "unproven carried JS local",
            Self::Full => "trace too long",
            Self::Speculation => "speculated guard varies in the loop",
        }
    }
}

impl From<IrError> for LoopError {
    fn from(_: IrError) -> Self {
        Self::Full
    }
}

/// True for the types whose values are constants (`none`, `false`, `true`): they never need a
/// `PHI` (LuaJIT `irt_ispri`).
const fn is_pri(t: IrType) -> bool {
    matches!(t.base(), IrType::NONE | IrType::FALSE | IrType::TRUE)
}

/// Sets and clears type flags of instruction `r`.
fn flag(buf: &mut IrBuf, r: IrRef, set: u8, clear: u8) {
    if !r.is_const()
        && let Some(ins) = buf.ins_mut(r)
    {
        ins.t = ins.t.without(clear).with(set);
    }
}

/// True when instruction `r` carries all of `flags`.
fn has(buf: &IrBuf, r: IrRef, flags: u8) -> bool {
    !r.is_const() && buf.ty(r).0 & flags == flags
}

/// The substitution state of one unroll.
struct Unroll {
    /// The `LOOP` ref: pre-roll refs are below it.
    invar: IrRef,
    /// `subst[r - REF_BIAS]`: the value of pre-roll ref `r` in the body (`IrRef(0)` when it
    /// was dropped).
    subst: Vec<IrRef>,
    /// `PHI` candidates (pre-roll refs).
    phis: Vec<IrRef>,
    /// The candidates a forwarded load made, each with that load (a pre-roll instruction).
    forwarded: Vec<(IrRef, u16)>,
}

impl Unroll {
    /// The body value of `r` (constants and literals unchanged).
    fn sub(&self, r: u16) -> u16 {
        if r >= REF_BIAS && r < self.invar.0 {
            self.subst[usize::from(r - REF_BIAS)].0
        } else {
            r
        }
    }

    /// Records `r` as a `PHI` candidate (marking it).
    fn candidate(&mut self, buf: &mut IrBuf, r: IrRef) -> Result<(), LoopError> {
        flag(buf, r, IrType::PHI, 0);
        if self.phis.len() >= MAX_PHI {
            return Err(LoopError::TooManyPhis);
        }
        self.phis.push(r);
        Ok(())
    }
}

/// Optimises the loop the recorder left in `buf` (module docs) for the host's backend. On
/// failure `buf` is exactly as it was.
///
/// # Errors
/// Why the loop was left unoptimised.
pub fn optimize(buf: &mut IrBuf, opt: &mut Opt) -> Result<(), LoopError> {
    optimize_with(buf, opt, Carried::HOST, &[], None)
}

/// [`optimize`] for a backend that carries `carried` values around a loop.
///
/// # Errors
/// Why the loop was left unoptimised.
pub fn optimize_within(buf: &mut IrBuf, opt: &mut Opt, carried: Carried) -> Result<(), LoopError> {
    optimize_with(buf, opt, carried, &[], None)
}

/// [`optimize`] that fails with [`LoopError::Speculation`] when one of the guards `watch` is
/// not loop invariant (the body would test it in every iteration).
///
/// # Errors
/// As [`optimize`].
pub fn optimize_watching(
    buf: &mut IrBuf,
    opt: &mut Opt,
    watch: &[IrRef],
    fixed: Option<&LiveSets>,
) -> Result<(), LoopError> {
    optimize_with(buf, opt, Carried::HOST, watch, fixed)
}

/// [`optimize_within`] and [`optimize_watching`] in one.
fn optimize_with(
    buf: &mut IrBuf,
    opt: &mut Opt,
    carried: Carried,
    watch: &[IrRef],
    fixed: Option<&LiveSets>,
) -> Result<(), LoopError> {
    let invar = buf.nins();
    let nsnap = buf.snaps().len();
    if nsnap < 2 {
        return Err(LoopError::NotALoop);
    }
    let first = buf.snaps()[0];
    let looped = buf.snaps()[nsnap - 1];
    if first.ins != IrRef::FIRST
        || looped.ins != invar
        || first.depth != 0
        || looped.depth != 0
        || looped.is_sync()
        || invar <= IrRef::FIRST
    {
        return Err(LoopError::NotALoop);
    }
    let loopmap = buf.snap_entries(nsnap as u32 - 1).to_vec();
    if loopmap.iter().any(|e| e.is_frame()) {
        return Err(LoopError::Frames);
    }
    // The loads copied as loads (module docs, 6): none at first.
    let mut unforwarded: Vec<u16> = Vec::new();
    // The typed-array views guarded apart before `LOOP` ([`apart_views`]): none at first,
    // then those the first copy asks for, unless that loop fails.
    let mut apart: Vec<(IrRef, IrRef)> = Vec::new();
    let mut asked = false;
    let mut round = 0;
    loop {
        opt.set_recorded(Some(invar));
        let copy = unroll(buf, opt, invar, nsnap, &loopmap, &unforwarded, &apart, watch, fixed);
        opt.set_recorded(None);
        let state = match copy {
            Ok(state) => state,
            Err(_) if !apart.is_empty() => {
                loop_undo(buf, invar, looped, &loopmap);
                apart.clear();
                continue;
            }
            Err(error) => {
                loop_undo(buf, invar, looped, &loopmap);
                return Err(error);
            }
        };
        if !asked {
            asked = true;
            apart = apart_views(buf, &state);
            if !apart.is_empty() {
                loop_undo(buf, invar, looped, &loopmap);
                continue;
            }
        }
        if round == CAP_ROUNDS {
            break;
        }
        let more: Vec<u16> = over_the_cap(buf, &state, carried)
            .into_iter()
            .filter(|load| !unforwarded.contains(load))
            .collect();
        if more.is_empty() {
            break;
        }
        loop_undo(buf, invar, looped, &loopmap);
        unforwarded.extend(more);
        round += 1;
    }
    Ok(())
}

/// Most pairs of typed-array views a loop guards apart ([`apart_views`]).
const MAX_APART: usize = 4;

/// The pairs of typed-array views to guard apart before `LOOP` (`mem::views_apart`) so that
/// the loop body `state` describes forwards its loads of loop-invariant elements: each such
/// load it still loads, for which every store of the iteration that may write the element is
/// an element store through another view. Empty when the iteration calls out (a call may
/// move a buffer) and past [`MAX_APART`] pairs.
///
/// The guard runs once, on the pre-roll's views, so every view it names must be the same
/// object in every iteration: its body value is the pre-roll ref itself and no `PHI` carries
/// it. The body's copies of the stores then go through the views the guard checked.
fn apart_views(buf: &IrBuf, state: &Unroll) -> Vec<(IrRef, IrRef)> {
    let invar = state.invar;
    let invariant = |r: IrRef| state.sub(r.0) == r.0 && !has(buf, r, IrType::PHI);
    let pre_roll = || (IrRef::FIRST.0..invar.0).map(IrRef);
    if pre_roll().any(|r| {
        let op = buf.op(r);
        op.is_atomic() || matches!(op, IrOp::CALLS | IrOp::CALLG | IrOp::LREV)
    }) {
        return Vec::new();
    }
    let Some(stores) = pre_roll()
        .filter(|&r| buf.op(r).is_memory_store())
        .map(|r| mem::store_loc(buf, buf.ins(r)))
        .collect::<Option<Vec<Loc>>>()
    else {
        return Vec::new();
    };
    let mut pairs = Vec::new();
    for r in (invar.0 + 1..buf.nins().0).map(IrRef) {
        let ins = buf.ins(r);
        // An element address computed in the pre-roll: the same element in every iteration.
        if ins.op() != IrOp::XLOAD || ins.ref1() >= invar || !invariant(ins.ref1()) {
            continue;
        }
        let (Some(loc), Some(view)) = (mem::load_loc(buf, ins), mem::element_view(buf, ins.ref1()))
        else {
            continue;
        };
        if mem::lifetime(buf, ins, loc) == mem::Life::Volatile || !invariant(view) {
            continue;
        }
        let mut wanted = pairs.clone();
        let apart = stores.iter().all(|&stored| {
            if mem::alias(buf, loc, stored) == mem::Alias::No {
                return true;
            }
            let Loc::Raw { ptr, .. } = stored else { return false };
            match mem::element_view(buf, ptr) {
                Some(other) if other != view && invariant(other) => {
                    let pair = (view.min(other), view.max(other));
                    if !wanted.contains(&pair) {
                        wanted.push(pair);
                    }
                    true
                }
                _ => false,
            }
        });
        if apart && wanted.len() <= MAX_APART {
            pairs = wanted;
        }
    }
    pairs
}

/// The loads to copy as loads so that the loop `state` describes keeps within `carried`:
/// empty when it does, or when no forwarded load made the `PHI`s over the cap.
fn over_the_cap(buf: &IrBuf, state: &Unroll, carried: Carried) -> Vec<u16> {
    let invar = state.invar;
    let float = |r: IrRef| buf.ty(r).base() == IrType::FLT;
    let phis: Vec<(IrRef, IrRef)> = (invar.0 + 1..buf.nins().0)
        .map(IrRef)
        .filter(|&r| buf.op(r) == IrOp::PHI)
        .map(|r| (buf.ins(r).ref1(), buf.ins(r).ref2()))
        .collect();
    let lefts: Vec<IrRef> = phis.iter().map(|&(left, _)| left).collect();
    let floats = lefts.iter().filter(|&&r| float(r)).count();
    let mut excess = [
        (lefts.len() - floats).saturating_sub(carried.gpr),
        floats.saturating_sub(carried.fpr),
    ];
    // Independent float PHIs need no shuffling: copying between their spill slots
    // (`asm::phi`) costs less than the load and its type guard.
    let apart = phis
        .iter()
        .filter(|&&(left, _)| float(left))
        .all(|&(left, right)| {
            !lefts.contains(&right)
                && phis
                    .iter()
                    .filter(|&&(l, r)| l == left || r == right)
                    .count()
                    == 1
        });
    if apart {
        excess[1] = 0;
    }
    if excess == [0, 0] {
        return Vec::new();
    }
    // The forwarded load a carried value comes from: its own, or that of the value it is
    // derived from (through its defining instruction's operands, nearest first).
    let origin = |left: IrRef| -> Option<u16> {
        let mut work = vec![left];
        let mut steps = 0;
        while let Some(r) = work.pop() {
            if let Some(&(_, load)) = state.forwarded.iter().find(|(made, _)| *made == r) {
                return Some(load);
            }
            steps += 1;
            if steps > MAX_PHI || r.is_const() || r < IrRef::FIRST || r >= invar {
                continue;
            }
            let ins = buf.ins(r);
            let info = ins.op().info();
            for (mode, operand) in [(info.op2, ins.op2), (info.op1, ins.op1)] {
                if mode == Operand::Ref && operand >= REF_BIAS && operand < r.0 {
                    work.push(IrRef(operand));
                }
            }
        }
        None
    };
    // Per load: the carried values of each class it accounts for.
    let mut loads: Vec<(u16, [usize; 2])> = Vec::new();
    for &left in &lefts {
        let Some(load) = origin(left) else {
            continue;
        };
        let class = usize::from(float(left));
        if let Some((_, counts)) = loads.iter_mut().find(|(known, _)| *known == load) {
            counts[class] += 1;
        } else {
            let mut counts = [0, 0];
            counts[class] = 1;
            loads.push((load, counts));
        }
    }
    // The costliest first (the later one of two alike: the earlier is the likelier to be
    // loop state proper), until each class is within its cap.
    let mut picked = Vec::new();
    for class in 0..2 {
        loads.sort_by(|a, b| b.1[class].cmp(&a.1[class]).then(b.0.cmp(&a.0)));
        for &(load, counts) in &loads {
            if excess[class] == 0 || counts[class] == 0 {
                break;
            }
            if !picked.contains(&load) {
                picked.push(load);
                excess[0] = excess[0].saturating_sub(counts[0]);
                excess[1] = excess[1].saturating_sub(counts[1]);
            }
        }
    }
    picked
}

/// Copy-substitutes the recorded iteration after `LOOP` and emits the `PHI`s.
fn unroll(
    buf: &mut IrBuf,
    opt: &mut Opt,
    invar: IrRef,
    nsnap: usize,
    loopmap: &[SnapEntry],
    unforwarded: &[u16],
    apart: &[(IrRef, IrRef)],
    watch: &[IrRef],
    fixed: Option<&LiveSets>,
) -> Result<Unroll, LoopError> {
    // Snapshot 0 at the header with nothing changed covers nothing in the body: the copies of
    // its instructions run under the loop snapshot, the state at the start of every body
    // iteration (LuaJIT starts at snapshot 1). One the recorder moved past the header is
    // copied like the others.
    let first = buf.snaps()[0];
    let mut osnap = usize::from(first.pc == buf.snaps()[nsnap - 1].pc && first.nent == 0);
    let mut state = Unroll {
        invar,
        subst: (REF_BIAS..invar.0).map(IrRef).collect(),
        phis: Vec::new(),
        forwarded: Vec::new(),
    };
    let first_callg = (IrRef::FIRST.0..invar.0)
        .map(IrRef)
        .find(|&r| buf.op(r) == IrOp::CALLG);
    let has_callg = first_callg.is_some();
    let (bounds, items) = closed_range_bounds(buf, invar, loopmap);
    // Counter guards run under the loop snapshot, outside the copied iteration.
    let counters = narrow::bound_counters(buf, invar, loopmap)?;
    let induction = induction_range_bounds(buf, invar, loopmap, &counters)?;
    let mut narrowed = narrow::bound_affine(buf, invar, loopmap, &counters)?;
    narrowed.extend(range_advances(buf, invar, loopmap)?);
    for &(a, b) in apart {
        mem::views_apart(buf, a, b)?;
    }
    // Pre-hoist `ptr ADD(inv_ptr, BSHL(inv_off, k))` for body `ptr ADD(inv_ptr, BSHL(ADD(var, inv_off), k))`
    // addressing (`a[row_base + i]`). Wrapping 64-bit arithmetic makes `(p + ((v + c) << k))`
    // bit-exact with `((p + (c << k)) + (v << k))`.
    let effects = PreRollEffects::new(buf, invar);
    let hoisted_ptrs = hoist_ptr_bases(buf, invar, loopmap, effects)?;
    // Share a preheader minimum across same-index guards, without choosing which
    // guard will survive the individual range proofs in the body.
    let abc_lengths = hoist_min_abc_lengths(buf, invar, loopmap, effects)?;
    // Prepare preheader `i64` initial values (and limits) for counted `int` induction variables
    // that already convert to `i64` in the pre-roll, so `opt::narrow` can widen the counter
    // `PHI` to `i64` and drop the per-iteration `CONV int.i64` shift.
    let wide_inits = if has_callg {
        Vec::new()
    } else {
        preheader_wide_counters(buf, invar, loopmap, effects, &counters)?
    };
    if buf.nins() != invar {
        // The preheader guards and the loop body restore the same guest slots, but not
        // from the same machine locations: LOOP shuffles the loop-carried registers.
        // Give the body its own exit before that shuffle can introduce a RENAME.
        let header = buf.snaps()[nsnap - 1];
        buf.snapshot(header.pc, header.topslot, header.depth, header.flags, loopmap)?;
    }
    let lp = buf.emit(IrOp::LOOP, IrType::NIL.guarded(), 0, 0)?;
    let mut late = Late::new(buf, invar, lp, loopmap);
    let kept_int = pre_roll_kept_ints(buf, invar, loopmap);
    let mut after_callg = false;
    // The body copy of the snapshot being substituted ([`subst_snap`]).
    let mut nmap: Vec<SnapEntry> = Vec::new();
    // Only the fixed slots which a backedge value could complete, until the first
    // CALLG. A value once dead at a publication cannot be inherited again at a
    // later input without an intervening definition providing the SSA source.
    let merge_fixed = fixed.filter(|sets| loopmap.iter().any(|e| e.slot() < sets.framesize()));
    let mut kept = Vec::<u64>::new();
    // Pre-roll `unbox_wide` calls whose body copy is the loop-carried `i64` ([`wide_forward`]).
    let mut elided: Vec<u16> = Vec::new();
    // `(box, alloc)`: a body `UNBOX` of the carried `BOX alloc` taken as the carried `alloc`
    // ([`carried_unbox`]), checked once the body is complete.
    let mut carried: Vec<(IrRef, IrRef)> = Vec::new();
    // `(int_val, raw)`: a body `CONV int.i64` of a carried `CONV raw.int` taken as the
    // carried `i64` ([`carried_int_i64`]), checked once the body is complete.
    let mut carried_raw: Vec<(IrRef, IrRef)> = Vec::new();
    for ins in IrRef::FIRST.0..invar.0 {
        while osnap < nsnap - 1 && buf.snaps()[osnap].ins.0 <= ins {
            // After a `CALLG` the frame in memory is current: a snapshot there lists what the
            // trace changed since, and the loop snapshot's values may be stale.
            let merge = first_callg.is_none_or(|callg| buf.snaps()[osnap].ins <= callg);
            let fallback = if merge { loopmap } else { &[] };
            drop_exitless(buf, lp);
            subst_snap(buf, osnap as u32, fallback, &state, merge_fixed, &kept, &mut nmap)?;
            osnap += 1;
        }
        let ir = buf.ins(IrRef(ins));
        let op = ir.op();
        if !after_callg && let Some(sets) = merge_fixed
            && crate::helpers::collecting_publication(ir)
        {
            let pc = crate::ir::snap::published_pc(buf, IrRef(ins));
            if let Some(row) = sets.row_containing(pc) {
                let bits = sets.temporaries(row);
                if kept.is_empty() {
                    kept.extend_from_slice(bits);
                } else {
                    for (word, &live) in kept.iter_mut().zip(bits) { *word &= live; }
                }
            }
        }
        if op == IrOp::NOP {
            // Removed by DCE: nothing to copy.
            continue;
        }
        let t = ir.t.without(IrType::PHI | IrType::MARK);
        if op == IrOp::SLOAD
            && !after_callg
            && let Some(wide) = wide_forward(buf, IrRef(ins), invar, loopmap)
        {
            // The loop-carried wide int itself (a `PHI` candidate), never a `BOX` of it.
            state.subst[usize::from(ins - REF_BIAS)] = wide;
            if !has(buf, wide, IrType::PHI) {
                state.candidate(buf, wide)?;
            }
            continue;
        }
        if op == IrOp::CALLN && ir.op2 == UNBOX_WIDE.0 {
            let wide = IrRef(state.sub(ir.op1));
            if wide.0 != ir.op1 && buf.ty(wide).base() == IrType::I64 {
                state.subst[usize::from(ins - REF_BIAS)] = wide;
                elided.push(ins);
                continue;
            }
        }
        if range_bounded(buf, &bounds, &items, &induction, &state, IrRef(ins)) {
            // A pre-roll endpoint guard, or a check of a later item it covers.
            continue;
        }
        if op == IrOp::NE && elided.contains(&ir.op1) {
            // The refusal guard of an elided `unbox_wide`: the carried `i64` needs no check
            // (it may be -2**63 after an `i64` `ADDOV`).
            continue;
        }
        let r = if op == IrOp::SLOAD {
            let reload = if after_callg {
                Reload::Always
            } else {
                Reload::Unlisted(has_callg)
            };
            forward_sload(buf, opt, IrRef(ins), t, loopmap, reload)?
        } else {
            let op1 = state.sub(ir.op1);
            let op2 = state.sub(ir.op2);
            let class = op.info().class;
            let pure = matches!(class, OpClass::Guard | OpClass::Pure | OpClass::Addr);
            if pure && op != IrOp::POLL && op1 == ir.op1 && op2 == ir.op2 {
                // A loop-invariant instruction: the pre-roll's copy serves.
                continue;
            }
            if watch.contains(&IrRef(ins)) {
                return Err(LoopError::Speculation);
            }
            if op == IrOp::CALLG {
                after_callg = true;
            }
            if op == IrOp::ABC
                && op1 == ir.op1
                && let Some(&(_, len)) = abc_lengths.iter().find(|&&(at, _)| at == IrRef(ins))
            {
                // Every unproved member requests the same guard. Only an actual earlier
                // check can cover it: the synthetic minimum was never checked in the
                // pre-roll, even if substitution made the index invariant (abc_invar).
                buf.cse(op, t, len.0, op2)?
            } else if let Some(alloc) = carried_unbox(buf, invar, (op, t), op1, op2) {
                carried.push((IrRef(op1), alloc));
                alloc
            } else if let Some(raw) = carried_int_i64(buf, invar, (op, t), op1, op2) {
                carried_raw.push((IrRef(op1), raw));
                raw
            } else if unforwarded.contains(&ins) {
                // Over the cap with it forwarded (module docs, 6): the load itself, which
                // reads what the previous iteration stored.
                buf.emit(op, t, op1, op2)?
            } else if op == IrOp::CONV
                && ir.op2 == conv_mode(IrType::INT, IrType::I64)
                && !kept_minmax_select(buf, &kept_int, ir.ref1())
                && let Some(wide) = widen(buf, opt, &mut state, lp, IrRef(op1), 4)?
            {
                wide
            } else if op == IrOp::ADD
                && t.base() == IrType::PTR
                && let Some(rebased) =
                    rebase_ptr_add(buf, opt, &mut state, &hoisted_ptrs, IrRef(op1), IrRef(op2))?
            {
                rebased
            } else if matches!(op, IrOp::MIN | IrOp::MAX)
                && matches!(t.base(), IrType::INT | IrType::I64)
                && let Some(bound) = reassociate(buf, opt, &mut state, &mut late, (op, t), IrRef(op1), IrRef(op2))?
            {
                bound
            } else if matches!(op, IrOp::CMPEQ | IrOp::CMPNE | IrOp::CMPLT | IrOp::CMPLE)
                && let Some(cmp) = widen_cmp(buf, opt, &mut state, invar, lp, op, IrRef(op1), IrRef(op2))?
            {
                cmp
            } else {
                // Proved in the pre-roll not to overflow in the body (`narrow::bound_affine`).
                let (op, t) = match op {
                    IrOp::ADDOV if narrowed.contains(&IrRef(ins)) => (IrOp::ADD, t.without(IrType::GUARD)),
                    IrOp::SUBOV if narrowed.contains(&IrRef(ins)) => (IrOp::SUB, t.without(IrType::GUARD)),
                    IrOp::MULOV if narrowed.contains(&IrRef(ins)) => (IrOp::MUL, t.without(IrType::GUARD)),
                    _ => (op, t),
                };
                match opt.emit(buf, op, t, op1, op2)? {
                    Folded::Ref(r) => r,
                    Folded::Drop => IrRef::NONE_OPERAND,
                    Folded::Fail(_) => return Err(LoopError::GuardFails),
                }
            }
        };
        state.subst[usize::from(ins - REF_BIAS)] = r;
        if r == IrRef(ins) || r == IrRef::NONE_OPERAND {
            continue;
        }
        if r < invar {
            // A loop-carried dependency (or a constant): a potential PHI, and its type must
            // be the recorded one.
            if !r.is_const() && !has(buf, r, IrType::PHI) && !is_pri(buf.ty(r)) {
                state.candidate(buf, r)?;
                if memory_load(op) {
                    state.forwarded.push((r, ins));
                }
            }
            if buf.ty(r).base() != t.base() {
                return Err(LoopError::TypeInstability);
            }
        } else {
            let body = buf.ins(r);
            let hint = IrRef(body.op1);
            if matches!(body.op(), IrOp::CONV | IrOp::BOX | IrOp::UNBOX)
                && hint < invar
                && !hint.is_const()
                && !has(buf, hint, IrType::PHI)
            {
                // A conversion of a loop-carried value may need its PHI (LuaJIT's CONV hint);
                // so does a box or unbox, which load forwarding appends around a pre-roll
                // value (a load from a loop-carried allocation forwarded to the pre-roll's
                // store).
                state.candidate(buf, hint)?;
                if memory_load(op) {
                    state.forwarded.push((hint, ins));
                }
            }
        }
    }
    // The carried box must be the box of the carried allocation in every iteration: the body
    // boxes the allocation's copy (FOLD never changes a fresh allocation or its box).
    for &(boxed, alloc) in &carried {
        let (next_box, next_alloc) = (IrRef(state.sub(boxed.0)), IrRef(state.sub(alloc.0)));
        let ins = buf.ins(next_box);
        let boxes = next_box > invar
            && ins.op() == IrOp::BOX
            && ins.ref1() == next_alloc
            && next_alloc > invar
            && buf.op(next_alloc).is_sinkable();
        if !boxes {
            return Err(LoopError::CarriedBox);
        }
    }
    for &(int_val, raw) in &carried_raw {
        let (next_int, next_raw) = (IrRef(state.sub(int_val.0)), IrRef(state.sub(raw.0)));
        let ins = buf.ins(next_int);
        let matches = next_int > invar
            && next_raw > invar
            && ins.op() == IrOp::CONV
            && crate::ir::ops::conv_dst(ins.op2).base() == IrType::INT
            && (ins.ref1() == next_raw
                || (!next_raw.is_const()
                    && buf.op(next_raw) == IrOp::CONV
                    && buf.ins(next_raw).ref1() == ins.ref1()
                    && crate::ir::ops::conv_src(buf.ins(next_raw).op2).base()
                        == crate::ir::ops::conv_src(ins.op2).base()
                    && crate::ir::ops::conv_dst(buf.ins(next_raw).op2).base() == IrType::I64));
        if !matches {
            return Err(LoopError::CarriedBox);
        }
    }
    let onsnap = nsnap;
    // The end of the body: the state back at the header, and the loop's poll.
    let back: Vec<SnapEntry> = loopmap
        .iter()
        .map(|e| e.with_value(IrRef(state.sub(e.value().0))))
        .collect();
    let snap = buf.snaps()[nsnap - 1];
    drop_exitless(buf, lp);
    buf.snapshot(snap.pc, snap.topslot, 0, snap.flags, &back)?;
    buf.emit(IrOp::POLL, IrType::NIL.guarded(), 0, 0)?;
    let carried_values = image_carried(buf, &state);
    emit_phis(buf, &mut state, onsnap, loopmap, &carried_values)?;
    finish_wide_counters(buf, &wide_inits);
    Ok(state)
}

/// Lets the next snapshot replace the body's last one when no instruction it covers can exit
/// through it: no guard, nothing but pure, address and load operations (a copied guard the
/// proofs dropped leaves such a snapshot behind). Its entries would keep values alive that
/// nothing but it reads. The instructions it covered fall to the snapshot before, which no
/// exit of theirs uses either.
fn drop_exitless(buf: &mut IrBuf, lp: IrRef) {
    let Some(last) = buf.snaps().len().checked_sub(1) else { return };
    let snap = buf.snaps()[last];
    if snap.ins <= lp || snap.flags != 0 || snap.ins >= buf.nins() {
        return;
    }
    let exits = (snap.ins.0..buf.nins().0).map(IrRef).any(|r| {
        let ins = buf.ins(r);
        ins.t.is_guard()
            || !matches!(ins.op().info().class, OpClass::Pure | OpClass::Addr | OpClass::Load)
            || matches!(ins.op(), IrOp::CALLL)
    });
    let nins = buf.nins();
    if !exits && let Some(snap) = buf.snap_mut(last as u32) {
        // Covering nothing, it is merged into the next snapshot.
        snap.ins = nins;
    }
}

/// Pre-roll `int` instructions that remain live as `int` across the loop (needed by the loop
/// snapshot, a store/call, or a compare guard), so [`widen`] does not duplicate a `MIN`/`MAX`/
/// `SELECT` tree into `i64` when its `int` version cannot die.
fn pre_roll_kept_ints(buf: &IrBuf, invar: IrRef, loopmap: &[SnapEntry]) -> Vec<bool> {
    let n = usize::from(invar.0 - REF_BIAS);
    let mut kept = vec![false; n];
    let mark = |kept: &mut [bool], r: IrRef| {
        if !r.is_const() && r >= IrRef::FIRST && r < invar {
            kept[usize::from(r.0 - REF_BIAS)] = true;
        }
    };
    for e in loopmap {
        if !e.is_frame() && !e.is_store() {
            mark(&mut kept, e.value());
        }
    }
    for raw in (IrRef::FIRST.0..invar.0).rev() {
        let r = IrRef(raw);
        let ins = buf.ins(r);
        let op = ins.op();
        let idx = usize::from(raw - REF_BIAS);
        let root = matches!(
            op,
            IrOp::ASTORE | IrOp::FSTORE | IrOp::ISTORE | IrOp::CALLA | IrOp::CALLS | IrOp::CALLG | IrOp::CALLN | IrOp::CALLL
                | IrOp::EQ | IrOp::NE | IrOp::LT | IrOp::LE | IrOp::GT | IrOp::GE
        );
        if root {
            kept[idx] = true;
        }
        if !kept[idx] {
            continue;
        }
        if op == IrOp::CONV && ins.op2 == conv_mode(IrType::INT, IrType::I64) {
            continue;
        }
        let info = op.info();
        if info.op1 == Operand::Ref {
            mark(&mut kept, ins.ref1());
        }
        if info.op2 == Operand::Ref {
            mark(&mut kept, ins.ref2());
        }
    }
    kept
}

/// True when `src` is a pre-roll `MIN`/`MAX`/`SELECT` whose `int` value stays live across the
/// loop: widening it to `i64` for a `CONV int.i64` would compute the whole tree twice.
fn kept_minmax_select(buf: &IrBuf, kept_int: &[bool], src: IrRef) -> bool {
    if src.is_const() || src < IrRef::FIRST {
        return false;
    }
    let idx = usize::from(src.0 - REF_BIAS);
    kept_int.get(idx).copied().unwrap_or(false)
        && matches!(buf.op(src), IrOp::MIN | IrOp::MAX | IrOp::SELECT)
}

/// True when pre-roll instruction `r` is a `MIN`/`MAX` or computes one through a small chain
/// of `SELECT`/`ADD`/`ADDOV`/`SUB`/`SUBOV` (e.g. `l0 = d0 if ca == cb0 else min(l0, v) + 1`).
fn feeds_minmax(buf: &IrBuf, invar: IrRef, r: IrRef, depth: u8) -> bool {
    if r.is_const() || r < IrRef::FIRST || r >= invar {
        return false;
    }
    let ins = buf.ins(r);
    match ins.op() {
        IrOp::MIN | IrOp::MAX => true,
        _ if depth == 0 => false,
        IrOp::SELECT if !ins.ref2().is_const() && buf.op(ins.ref2()) == IrOp::CARG => {
            let pair = buf.ins(ins.ref2());
            feeds_minmax(buf, invar, pair.ref1(), depth - 1)
                || feeds_minmax(buf, invar, pair.ref2(), depth - 1)
        }
        IrOp::ADD | IrOp::ADDOV | IrOp::SUB | IrOp::SUBOV => {
            feeds_minmax(buf, invar, ins.ref1(), depth - 1)
                || feeds_minmax(buf, invar, ins.ref2(), depth - 1)
        }
        _ => false,
    }
}

/// Body values that depend on what an earlier iteration computed ([`reassociate`]):
/// - Tier 2: a loop-carried `MIN`/`MAX` recurrence named by `loopmap` (directly or wrapped in
///   `SELECT`/arithmetic, or its `int.i64` conversion), or any value computed from one;
/// - Tier 1: a load from an array the loop also stores into at a different address (a typed
///   array's or a list's elements, by the base [`element_base`] names, excluding same-address
///   read-modify-write `row[i]` loads), or a value computed from one.
/// A load's address does not make it late. Tiers are filled in ref order as the body grows.
struct Late {
    /// `(element_base, store_addr)` of each pre-roll `XSTORE` and `ASTORE`.
    stored: Vec<(IrRef, IrRef)>,
    /// Pre-roll `MIN`/`MAX` recurrences carried around the loop by `loopmap` (and their `i64` conversions).
    recur: Vec<IrRef>,
    /// The first body ref (after `LOOP`).
    first: IrRef,
    /// `tiers[r - first]`: lateness tier of body ref `r` (0 early, 1 memory, 2 direct recurrence).
    tiers: Vec<u8>,
}

impl Late {
    fn new(buf: &IrBuf, invar: IrRef, lp: IrRef, loopmap: &[SnapEntry]) -> Self {
        let stored = (IrRef::FIRST.0..lp.0)
            .map(IrRef)
            .filter(|&r| matches!(buf.op(r), IrOp::XSTORE | IrOp::ASTORE))
            .map(|r| {
                let addr = buf.ins(r).ref1();
                (element_base(buf, addr), addr)
            })
            .collect();
        let mut recur: Vec<IrRef> = loopmap
            .iter()
            .filter(|e| !e.is_frame() && !e.is_store())
            .map(|e| e.value())
            .filter(|&r| feeds_minmax(buf, invar, r, 3))
            .collect();
        // Also seed `CONV r int.i64` of a carried `MIN`/`MAX` for widened trees.
        let wide_conv = conv_mode(IrType::INT, IrType::I64);
        for raw in IrRef::FIRST.0..invar.0 {
            let r = IrRef(raw);
            let ins = buf.ins(r);
            if ins.op() == IrOp::CONV && ins.op2 == wide_conv && recur.contains(&ins.ref1()) {
                recur.push(r);
            }
        }
        Self { stored, recur, first: IrRef(lp.0 + 1), tiers: Vec::new() }
    }

    fn tier(&mut self, buf: &IrBuf, state: &Unroll, r: IrRef) -> u8 {
        if r.is_const() {
            return 0;
        }
        if r < self.first {
            return if self.recur.contains(&r) { 2 } else { 0 };
        }
        while usize::from(self.first.0) + self.tiers.len() <= usize::from(r.0) {
            let at = IrRef(self.first.0 + self.tiers.len() as u16);
            let ins = buf.ins(at);
            let tier = if matches!(ins.op(), IrOp::XLOAD | IrOp::ALOAD) {
                let load_addr = ins.ref1();
                let base = element_base(buf, load_addr);
                u8::from(self.stored.iter().any(|&(sb, sa)| {
                    (base == sb || base.0 == state.sub(sb.0))
                        && load_addr != sa
                        && load_addr.0 != state.sub(sa.0)
                }))
            } else {
                let info = ins.op().info();
                let of = |x: u16| {
                    let x = IrRef(x);
                    if x.is_const() {
                        0
                    } else if x < self.first {
                        if self.recur.contains(&x) { 2 } else { 0 }
                    } else {
                        self.tiers[usize::from(x.0 - self.first.0)]
                    }
                };
                let t1 = if info.op1 == Operand::Ref { of(ins.op1) } else { 0 };
                let t2 = if info.op2 == Operand::Ref { of(ins.op2) } else { 0 };
                t1.max(t2)
            };
            self.tiers.push(tier);
        }
        self.tiers[usize::from(r.0 - self.first.0)]
    }
}

/// The array an element address `ptr` indexes: `ptr` with its `ADD`/`AREF` offsets taken off.
fn element_base(buf: &IrBuf, mut ptr: IrRef) -> IrRef {
    for _ in 0..4 {
        if ptr.is_const() || !matches!(buf.op(ptr), IrOp::ADD | IrOp::AREF) || buf.ty(ptr).base() != IrType::PTR {
            break;
        }
        ptr = buf.ins(ptr).ref1();
    }
    ptr
}

/// Splits an integer `ADD`/`ADDOV` with a non-zero small constant into `(base, k_ref, k)`.
fn add_const_parts(buf: &IrBuf, r: IrRef, t: IrType) -> Option<(IrRef, IrRef, i64)> {
    if r.is_const() {
        return None;
    }
    let ins = buf.ins(r);
    if !matches!(ins.op(), IrOp::ADD | IrOp::ADDOV) || ins.t.base() != t.base() {
        return None;
    }
    let (a, b) = (ins.ref1(), ins.ref2());
    let (base, kref) = if b.is_const() {
        (a, b)
    } else if a.is_const() {
        (b, a)
    } else {
        return None;
    };
    let k = narrow::integer_constant(buf, kref)?;
    (k != 0 && k.abs() <= (1i64 << 28)).then_some((base, kref, k))
}

/// Rewrites an `int` comparison `op(CONV x i64.int, inv)` (or swapped) where `CONV` is an
/// unguarded body conversion (so `x` already fits in `int`) and `inv` is a loop-invariant
/// `int` (`< invar` or `KINT`) into `op(x, CONV inv int.i64)`: the invariant's conversion is
/// CSE'd across unrolled copies, eliminating the per-element `i64 -> int` shift (`lsl #17`).
fn widen_cmp(
    buf: &mut IrBuf,
    opt: &mut Opt,
    state: &mut Unroll,
    invar: IrRef,
    lp: IrRef,
    op: IrOp,
    a: IrRef,
    b: IrRef,
) -> Result<Option<IrRef>, LoopError> {
    let i64_to_int = conv_mode(IrType::I64, IrType::INT);
    let unguarded_i64 = |r: IrRef| {
        if r.is_const() || r <= lp {
            return None;
        }
        let ins = buf.ins(r);
        (ins.op() == IrOp::CONV && !ins.t.is_guard() && ins.op2 == i64_to_int).then(|| ins.ref1())
    };
    let invariant_int = |r: IrRef| {
        buf.ty(r).base() == IrType::INT
            && (r.is_const() || (r < invar && state.sub(r.0) == r.0))
    };
    let (xa, xb) = if let Some(raw) = unguarded_i64(a) && invariant_int(b) {
        let wide_b = if let Some(k) = narrow::integer_constant(buf, b) {
            buf.ki64(k)?
        } else {
            emit_copy(buf, opt, state, (IrOp::CONV, IrType::I64), b, conv_mode(IrType::INT, IrType::I64))?
        };
        (raw, wide_b)
    } else if let Some(raw) = unguarded_i64(b) && invariant_int(a) {
        let wide_a = if let Some(k) = narrow::integer_constant(buf, a) {
            buf.ki64(k)?
        } else {
            emit_copy(buf, opt, state, (IrOp::CONV, IrType::I64), a, conv_mode(IrType::INT, IrType::I64))?
        };
        (wide_a, raw)
    } else {
        return Ok(None);
    };
    Ok(Some(emit_copy(buf, opt, state, (op, IrType::BOOL), xa, xb.0)?))
}

/// Conservative check that `r + k` (`|k| <= 2^28`) cannot overflow `t` (`INT` or `I64`).
/// For `INT` with `k > 0`, only an upper bound `<= 2^40` is needed (adding positive `k` cannot
/// underflow); with `k < 0`, only a lower bound `>= -2^40` is needed. When `recur_bound` is
/// `Some(recur)`, pre-roll recurrence seeds in `recur` are also trusted via their pre-roll
/// definition (sound when the current `MIN`/`MAX` bounds the recurrence in the body too).
fn offset_safe(
    buf: &IrBuf,
    r: IrRef,
    t: IrType,
    k: i64,
    first: IrRef,
    recur_bound: Option<&[IrRef]>,
    depth: u8,
) -> bool {
    const I64_LIM: i64 = 1i64 << 50;
    const INT_LIM: i64 = 1i64 << 40;
    if let Some(c) = narrow::integer_constant(buf, r) {
        return if t.base() == IrType::I64 {
            c.abs() <= I64_LIM
        } else if k > 0 {
            c <= INT_LIM
        } else {
            c >= -INT_LIM
        };
    }
    if depth == 0 || r < IrRef::FIRST {
        return false;
    }
    if r < first && recur_bound.is_some_and(|recur| recur.contains(&r)) {
        return offset_safe(buf, r, t, k, IrRef::FIRST, None, depth - 1);
    }
    // Pre-roll refs that may become PHIs cannot be trusted by their pre-roll def alone unless
    // their type itself guarantees the range (e.g. narrow `CONV` for `i64`, or `u32`->`int`).
    let ins = buf.ins(r);
    match ins.op() {
        IrOp::CONV => {
            let src = crate::ir::ops::conv_src(ins.op2).base();
            if t.base() == IrType::I64 {
                matches!(src, IrType::INT | IrType::U32 | IrType::I32 | IrType::U16 | IrType::U8 | IrType::BOOL)
            } else {
                matches!(src, IrType::U32 | IrType::I32 | IrType::U16 | IrType::U8 | IrType::BOOL)
            }
        }
        IrOp::MIN if r >= first => {
            if t.base() == IrType::INT && k > 0 {
                // `min(x, y) <= x` and `min(x, y) <= y`: either arm bounds it above.
                offset_safe(buf, ins.ref1(), t, k, first, recur_bound, depth - 1)
                    || offset_safe(buf, ins.ref2(), t, k, first, recur_bound, depth - 1)
            } else {
                offset_safe(buf, ins.ref1(), t, k, first, recur_bound, depth - 1)
                    && offset_safe(buf, ins.ref2(), t, k, first, recur_bound, depth - 1)
            }
        }
        IrOp::MAX if r >= first => {
            if t.base() == IrType::INT && k < 0 {
                offset_safe(buf, ins.ref1(), t, k, first, recur_bound, depth - 1)
                    || offset_safe(buf, ins.ref2(), t, k, first, recur_bound, depth - 1)
            } else {
                offset_safe(buf, ins.ref1(), t, k, first, recur_bound, depth - 1)
                    && offset_safe(buf, ins.ref2(), t, k, first, recur_bound, depth - 1)
            }
        }
        IrOp::SELECT if r >= first && !ins.ref2().is_const() && buf.op(ins.ref2()) == IrOp::CARG => {
            let pair = buf.ins(ins.ref2());
            offset_safe(buf, pair.ref1(), t, k, first, recur_bound, depth - 1)
                && offset_safe(buf, pair.ref2(), t, k, first, recur_bound, depth - 1)
        }
        IrOp::ADD | IrOp::ADDOV if r >= first => {
            add_const_parts(buf, r, t).is_some_and(|(base, _, _)| {
                offset_safe(buf, base, t, k, first, recur_bound, depth - 1)
            })
        }
        _ => false,
    }
}

/// The body's `op` (`MIN` or `MAX` of `int`s or `i64`s, typed `t`) of `a` and `b` with the
/// tree of the same op under them regrouped so that its late leaves ([`Late`]) come last: a
/// recurrence such as `min(up + 1, left + 1, diag + cost)` or `min(min(up, left) + 1, v)`
/// then passes one comparison per iteration instead of one per level. Exact for integers,
/// whose minimum and maximum are associative and commutative. `None` when every leaf has the
/// same tier or none is late.
fn reassociate(
    buf: &mut IrBuf,
    opt: &mut Opt,
    state: &mut Unroll,
    late: &mut Late,
    (op, t): (IrOp, IrType),
    a: IrRef,
    b: IrRef,
) -> Result<Option<IrRef>, LoopError> {
    const LEAVES: usize = 8;
    // Common-offset factoring: `min(a + k, b + k) ==> min(a, b) + k` (also when one side is
    // `min(x, y) + k`), keeping the exact same overflow checks already passed by `a` and `b`.
    if let (Some((a_base, a_kref, a_k)), Some((b_base, _, b_k))) =
        (add_const_parts(buf, a, t), add_const_parts(buf, b, t))
        && a_k == b_k
        && let Some(inner) = reassociate(buf, opt, state, late, (op, t), a_base, b_base)?
    {
        return Ok(Some(emit_copy(buf, opt, state, (IrOp::ADD, t), inner, a_kref.0)?));
    }

    let top_tier = late.tier(buf, state, a).max(late.tier(buf, state, b));
    if top_tier == 0 {
        return Ok(None);
    }

    let mut leaves = Vec::new();
    let mut pending = vec![b, a];
    let mut distributed = false;
    while let Some(x) = pending.pop() {
        let nested = !x.is_const() && x >= late.first && buf.op(x) == op && buf.ty(x).base() == t.base();
        if nested
            && late.tier(buf, state, x) == top_tier
            && leaves.len() + pending.len() + 2 <= LEAVES
        {
            pending.push(buf.ins(x).ref2());
            pending.push(buf.ins(x).ref1());
        } else if !distributed
            && x >= late.first
            && late.tier(buf, state, x) == top_tier
            && leaves.len() + pending.len() + 2 <= LEAVES
            && let Some((inner, kref, k)) = add_const_parts(buf, x, t)
            && !inner.is_const()
            && inner >= late.first
            && buf.op(inner) == op
            && buf.ty(inner).base() == t.base()
        {
            // Distribute `+ k` across `op(m1, m2)` when one arm is strictly later than the
            // other and both shifted arms are provably overflow-free (for a carried `MIN`/`MAX`
            // recurrence, the other leaf `v` of the current `MIN`/`MAX` bounds the recurrence
            // across iterations when `op == MIN && k > 0` or `op == MAX && k < 0`).
            let (m1, m2) = (buf.ins(inner).ref1(), buf.ins(inner).ref2());
            let (t1, t2) = (late.tier(buf, state, m1), late.tier(buf, state, m2));
            let other = if x == a { b } else { a };
            let recur_bound = (((op == IrOp::MIN && k > 0) || (op == IrOp::MAX && k < 0))
                && offset_safe(buf, other, t, k, late.first, None, 6))
            .then_some(late.recur.as_slice());
            if t1 != t2
                && offset_safe(buf, m1, t, k, late.first, recur_bound, 6)
                && offset_safe(buf, m2, t, k, late.first, recur_bound, 6)
            {
                distributed = true;
                let s1 = emit_copy(buf, opt, state, (IrOp::ADD, t), m1, kref.0)?;
                let s2 = emit_copy(buf, opt, state, (IrOp::ADD, t), m2, kref.0)?;
                pending.push(s2);
                pending.push(s1);
            } else {
                leaves.push(x);
            }
        } else {
            leaves.push(x);
        }
    }
    let max_tier = leaves.iter().map(|&x| late.tier(buf, state, x)).max().unwrap_or(0);
    if max_tier == 0 {
        return Ok(None);
    }
    let (behind, early): (Vec<IrRef>, Vec<IrRef>) = leaves
        .into_iter()
        .partition(|&x| late.tier(buf, state, x) == max_tier);
    let Some((&first, rest)) = early.split_first() else {
        return Ok(None);
    };
    if behind.is_empty() || (!distributed && rest.is_empty() && behind.len() == 1 && first == a && behind[0] == b) {
        return Ok(None);
    }
    let mut bound = first;
    for &x in rest.iter().chain(&behind) {
        bound = emit_copy(buf, opt, state, (op, t), bound, x.0)?;
    }
    Ok(Some(bound))
}

/// Emits `op` of the body values `a` and `b` (a literal `b` as is). A pre-roll instruction
/// FOLD/CSE answers with stands for its previous iteration's value in the body, as for any
/// copied instruction: a `PHI` candidate.
fn emit_copy(
    buf: &mut IrBuf,
    opt: &mut Opt,
    state: &mut Unroll,
    (op, t): (IrOp, IrType),
    a: IrRef,
    b: u16,
) -> Result<IrRef, LoopError> {
    let Folded::Ref(r) = opt.emit(buf, op, t, a.0, b)? else {
        return Err(LoopError::GuardFails);
    };
    if !r.is_const() && r >= IrRef::FIRST && r < state.invar && !has(buf, r, IrType::PHI) {
        state.candidate(buf, r)?;
    }
    Ok(r)
}

/// The `i64` value of the body's int `v` as `i64` arithmetic, when `v` is exact int
/// arithmetic: a checked `ADDOV`/`SUBOV`/`MULOV` (exact where the trace goes on), a plain
/// `ADD`/`SUB`/`MUL` (exact by the IR contract: a plain int op is proven not to overflow), a
/// `MIN`/`MAX` (one of its operands), or an int `SELECT` of such values; its operands widened
/// in turn, or converted. `CONV int.i64` of a sum, a product, a bound or a choice then shares
/// the conversion of its inputs instead of shifting each value, which also keeps a
/// loop-carried chain of them (`min(a + 1, …)` stored back each iteration) free of shifts. `None`
/// for anything else.
/// Each instruction is emitted as by [`emit_copy`].
fn widen(
    buf: &mut IrBuf,
    opt: &mut Opt,
    state: &mut Unroll,
    lp: IrRef,
    v: IrRef,
    depth: u32,
) -> Result<Option<IrRef>, LoopError> {
    if depth == 0 || v.is_const() || v <= lp {
        return Ok(None);
    }
    let ins = buf.ins(v);
    let wide_op = match ins.op() {
        IrOp::ADDOV | IrOp::SUBOV | IrOp::MULOV if ins.t.is_guard() => ins.op(),
        IrOp::ADD | IrOp::SUB | IrOp::MUL | IrOp::MIN | IrOp::MAX | IrOp::SELECT => ins.op(),
        _ => return Ok(None),
    };
    if ins.t.base() != IrType::INT {
        return Ok(None);
    }
    let emit = |buf: &mut IrBuf, opt: &mut Opt, state: &mut Unroll, op, t: IrType, a: IrRef, b: u16| {
        emit_copy(buf, opt, state, (op, t), a, b)
    };
    let operand = |buf: &mut IrBuf, opt: &mut Opt, state: &mut Unroll, x: IrRef| -> Result<IrRef, LoopError> {
        if let Some(k) = narrow::integer_constant(buf, x).filter(|_| buf.op(x) == IrOp::KINT) {
            return Ok(buf.ki64(k)?);
        }
        if let Some(wide) = widen(buf, opt, state, lp, x, depth - 1)? {
            return Ok(wide);
        }
        emit(buf, opt, state, IrOp::CONV, IrType::I64, x, conv_mode(IrType::INT, IrType::I64))
    };
    let (a, b) = (ins.ref1(), ins.ref2());
    let wide = if wide_op == IrOp::SELECT {
        let pair = buf.ins(b);
        if b.is_const() || pair.op() != IrOp::CARG {
            return Ok(None);
        }
        let (x, y) = (pair.ref1(), pair.ref2());
        let (x, y) = (operand(buf, opt, state, x)?, operand(buf, opt, state, y)?);
        let pair = emit(buf, opt, state, IrOp::CARG, IrType::NIL, x, y.0)?;
        emit(buf, opt, state, IrOp::SELECT, IrType::I64, a, pair.0)?
    } else {
        let plain = match wide_op {
            IrOp::ADD | IrOp::ADDOV => IrOp::ADD,
            IrOp::SUB | IrOp::SUBOV => IrOp::SUB,
            IrOp::MIN | IrOp::MAX => wide_op,
            _ => IrOp::MUL,
        };
        let (x, y) = (operand(buf, opt, state, a)?, operand(buf, opt, state, b)?);
        emit(buf, opt, state, plain, IrType::I64, x, y.0)?
    };
    Ok(Some(wide))
}

/// Whether `r` is a provably non-negative `i64` length load (or non-negative constant), so
/// signed `MIN` equals unsigned `min` for `ABC` bounds checks.
fn nonneg_length(buf: &IrBuf, r: IrRef) -> bool {
    if let Some(k) = buf.const_raw(r) {
        return (k as i64) >= 0;
    }
    if r < IrRef::FIRST {
        return false;
    }
    let ins = buf.ins(r);
    ins.op() == IrOp::FLOAD
        && ins.t.base() == IrType::I64
        && matches!(
            Field::from_u16(ins.op2),
            Some(
                Field::JsTaLength
                    | Field::ListLen
                    | Field::TupleLen
                    | Field::StrLength
                    | Field::BytesLen
                    | Field::ByteArrayLen
            )
        )
}

/// Coalesces groups of `ABC(inv_len_k, idx)` guards in `IrRef::FIRST..invar` that check the
/// same `idx` against 2+ distinct invariant non-negative lengths with no intervening stores or
/// calls. Returns `(guard, preheader minimum)` for every member of each group.
fn hoist_min_abc_lengths(
    buf: &mut IrBuf,
    invar: IrRef,
    loopmap: &[SnapEntry],
    effects: PreRollEffects,
) -> Result<Vec<(IrRef, IrRef)>, LoopError> {
    if effects.has_call {
        return Ok(Vec::new());
    }
    // Group `ABC` guards within each effect-free segment (broken by any store or call).
    let mut lengths = Vec::new();
    let mut mins: Vec<(IrRef, IrRef, IrRef)> = Vec::new();
    let mut segment: Vec<(IrRef, Vec<(IrRef, IrRef)>)> = Vec::new();
    let flush_segment = |buf: &mut IrBuf,
                             segment: &mut Vec<(IrRef, Vec<(IrRef, IrRef)>)>,
                             mins: &mut Vec<(IrRef, IrRef, IrRef)>,
                             lengths: &mut Vec<(IrRef, IrRef)>|
     -> Result<(), LoopError> {
        for (_, guards) in segment.drain(..) {
            if guards.len() < 2 {
                continue;
            }
            let mut uniq_lens: Vec<IrRef> = Vec::new();
            for &(_, len) in &guards {
                if !uniq_lens.contains(&len) {
                    uniq_lens.push(len);
                }
            }
            if uniq_lens.len() < 2 {
                continue;
            }
            let mut acc = uniq_lens[0];
            for &len in &uniq_lens[1..] {
                let (a, b) = if acc.0 <= len.0 { (acc, len) } else { (len, acc) };
                acc = if let Some(&(_, _, existing)) = mins.iter().find(|&&(x, y, _)| x == a && y == b) {
                    existing
                } else {
                    let m = buf.emit(IrOp::MIN, IrType::I64, a.0, b.0)?;
                    mins.push((a, b, m));
                    m
                };
            }
            lengths.extend(guards.into_iter().map(|(guard, _)| (guard, acc)));
        }
        Ok(())
    };
    for raw in IrRef::FIRST.0..invar.0 {
        let r = IrRef(raw);
        let ins = buf.ins(r);
        let op = ins.op();
        if op.info().class == OpClass::Store
            || matches!(op, IrOp::CALLG | IrOp::CALLS | IrOp::CALLN)
        {
            flush_segment(buf, &mut segment, &mut mins, &mut lengths)?;
            continue;
        }
        if op != IrOp::ABC {
            continue;
        }
        let (len, idx) = (ins.ref1(), ins.ref2());
        if idx.is_const()
            || !nonneg_length(buf, len)
            || !pre_roll_invariant(buf, invar, loopmap, effects, len, 4)
        {
            continue;
        }
        match segment.iter_mut().find(|(k, _)| *k == idx) {
            Some((_, list)) => list.push((r, len)),
            None => segment.push((idx, vec![(r, len)])),
        }
    }
    flush_segment(buf, &mut segment, &mut mins, &mut lengths)?;
    Ok(lengths)
}

/// Pre-hoisted base pointer: `(base_ptr, inv_off_i64, shift_k) -> shifted_ptr`.
type HoistedPtrs = Vec<(IrRef, IrRef, IrRef, IrRef)>;

/// Memory effects shared by the preheader proofs. An unknown address may alias both
/// raw memory and the heap; typed-array element writes cannot change heap metadata.
#[derive(Clone, Copy, Default)]
struct PreRollEffects {
    has_call: bool,
    writes_heap: bool,
    writes_raw: bool,
}

impl PreRollEffects {
    fn new(buf: &IrBuf, invar: IrRef) -> Self {
        let mut effects = Self::default();
        for r in (IrRef::FIRST.0..invar.0).map(IrRef) {
            let ins = buf.ins(r);
            let op = ins.op();
            if op.is_call() || op == IrOp::CALLG {
                effects.has_call = true;
            } else if op.info().side_effect() && !matches!(op, IrOp::USE | IrOp::OBAR | IrOp::ABAR | IrOp::PROF) {
                // Default every Store-class op (including LREV and future stores) to a
                // clobber. is_memory_store() alone misses bulk writes and atomic RMWs.
                effects.writes_raw = true;
                if !op.is_atomic() && !(op == IrOp::XSTORE && mem::element_view(buf, ins.ref1()).is_some()) {
                    effects.writes_heap = true;
                }
            }
        }
        effects
    }

    /// Whether a load may observe a different value next iteration at the same address.
    /// Volatile and thread state cannot be frozen even in a loop without explicit stores.
    fn may_write(self, buf: &IrBuf, load: IrIns) -> bool {
        let Some(loc) = mem::load_loc(buf, load) else {
            return true;
        };
        match mem::lifetime(buf, load, loc) {
            mem::Life::Volatile | mem::Life::Thread => true,
            mem::Life::Immutable => false,
            mem::Life::Version | mem::Life::Guest if load.op() == IrOp::XLOAD => self.has_call,
            _ if load.op() == IrOp::XLOAD => self.has_call || self.writes_raw,
            _ => self.has_call || self.writes_heap,
        }
    }
}

/// Loop snapshot entries that can supply a header slot, not deferred stores.
fn loop_slots(loopmap: &[SnapEntry]) -> impl Iterator<Item = &SnapEntry> {
    crate::ir::snap::values(loopmap).filter(|e| !e.is_store())
}

/// Whether pre-roll instruction `r` is provably loop-invariant across `loopmap`.
fn pre_roll_invariant(
    buf: &IrBuf,
    invar: IrRef,
    loopmap: &[SnapEntry],
    effects: PreRollEffects,
    r: IrRef,
    depth: u8,
) -> bool {
    if r.is_const() {
        return true;
    }
    if depth == 0 || r < IrRef::FIRST || r >= invar {
        return false;
    }
    let ins = buf.ins(r);
    if ins.op() != IrOp::SLOAD && loop_slots(loopmap).any(|e| e.value() == r) {
        return false;
    }
    match ins.op() {
        IrOp::SLOAD => !loop_slots(loopmap).any(|e| e.slot() == u32::from(ins.op1) && e.value() != r),
        op if memory_load(op) => {
            !effects.may_write(buf, ins)
                && pre_roll_invariant(buf, invar, loopmap, effects, ins.ref1(), depth - 1)
        }
        op => {
            let info = op.info();
            if !matches!(info.class, OpClass::Pure | OpClass::Addr) {
                return false;
            }
            (info.op1 != Operand::Ref
                || pre_roll_invariant(buf, invar, loopmap, effects, ins.ref1(), depth - 1))
                && (info.op2 != Operand::Ref
                    || pre_roll_invariant(buf, invar, loopmap, effects, ins.ref2(), depth - 1))
        }
    }
}

/// Finds an existing `CONV src int.i64` in `IrRef::FIRST..end` (or emits one).
fn ensure_i64_conv(buf: &mut IrBuf, src: IrRef) -> Result<IrRef, LoopError> {
    let mode = conv_mode(IrType::INT, IrType::I64);
    for raw in IrRef::FIRST.0..buf.nins().0 {
        let r = IrRef(raw);
        let ins = buf.ins(r);
        if ins.op() == IrOp::CONV && ins.op1 == src.0 && ins.op2 == mode {
            return Ok(r);
        }
    }
    Ok(buf.emit(IrOp::CONV, IrType::I64, src.0, mode)?)
}

/// Hoists `ptr ADD(base_ptr, BSHL(inv_off, k))` into the preheader for pre-roll address
/// expressions `ptr ADD(base_ptr, BSHL(var + inv_off, k))` so the loop body only computes
/// `ptr ADD(shifted_ptr, BSHL(var, k))`.
fn hoist_ptr_bases(
    buf: &mut IrBuf,
    invar: IrRef,
    loopmap: &[SnapEntry],
    effects: PreRollEffects,
) -> Result<HoistedPtrs, LoopError> {
    if effects.has_call {
        return Ok(Vec::new());
    }
    let mut hoisted = Vec::new();
    for r in IrRef::FIRST.0..invar.0 {
        let ins = buf.ins(IrRef(r));
        if ins.op() != IrOp::ADD || ins.t.base() != IrType::PTR {
            continue;
        }
        let (base_ptr, shift_ref) = (ins.ref1(), ins.ref2());
        if base_ptr.is_const()
            || shift_ref.is_const()
            || shift_ref < IrRef::FIRST
            || shift_ref >= invar
            || !pre_roll_invariant(buf, invar, loopmap, effects, base_ptr, 4)
        {
            continue;
        }
        let shift = buf.ins(shift_ref);
        if shift.op() != IrOp::BSHL || shift.t.base() != IrType::I64 {
            continue;
        }
        let k_ref = shift.ref2();
        let Some(k) = buf.const_raw(k_ref).filter(|&k| k <= 3) else {
            continue;
        };
        let _ = k;
        let idx = shift.ref1();
        if idx.is_const() || idx < IrRef::FIRST || idx >= invar {
            continue;
        }
        let idx_ins = buf.ins(idx);
        let (a, b, is_int) = if idx_ins.op() == IrOp::ADD && idx_ins.t.base() == IrType::I64 {
            (idx_ins.ref1(), idx_ins.ref2(), false)
        } else if idx_ins.op() == IrOp::CONV
            && idx_ins.op2 == conv_mode(IrType::INT, IrType::I64)
            && !idx_ins.ref1().is_const()
            && idx_ins.ref1() >= IrRef::FIRST
            && idx_ins.ref1() < invar
        {
            let inner = buf.ins(idx_ins.ref1());
            if matches!(inner.op(), IrOp::ADD | IrOp::ADDOV) && inner.t.base() == IrType::INT {
                (inner.ref1(), inner.ref2(), true)
            } else {
                continue;
            }
        } else {
            continue;
        };
        let a_inv = !a.is_const() && pre_roll_invariant(buf, invar, loopmap, effects, a, 4);
        let b_inv = !b.is_const() && pre_roll_invariant(buf, invar, loopmap, effects, b, 4);
        let inv_raw = match (a_inv, b_inv) {
            (true, false) => a,
            (false, true) => b,
            _ => continue,
        };
        let inv_i64 = if is_int {
            ensure_i64_conv(buf, inv_raw)?
        } else {
            inv_raw
        };
        if hoisted
            .iter()
            .any(|&(bp, io, kr, _)| bp == base_ptr && io == inv_i64 && kr == k_ref)
        {
            continue;
        }
        let inv_shift = buf.emit(IrOp::BSHL, IrType::I64, inv_i64.0, k_ref.0)?;
        let shifted = buf.emit(IrOp::ADD, IrType::PTR, base_ptr.0, inv_shift.0)?;
        hoisted.push((base_ptr, inv_i64, k_ref, shifted));
    }
    Ok(hoisted)
}

/// Rewrites a body `ptr ADD(base_ptr, BSHL(ADD(var, inv_i64), k))` using a pre-hoisted
/// `shifted_ptr = base_ptr + (inv_i64 << k)`.
fn rebase_ptr_add(
    buf: &mut IrBuf,
    opt: &mut Opt,
    state: &mut Unroll,
    hoisted: &HoistedPtrs,
    base_ptr: IrRef,
    shift_ref: IrRef,
) -> Result<Option<IrRef>, LoopError> {
    if hoisted.is_empty() || base_ptr.is_const() || shift_ref.is_const() || shift_ref < IrRef::FIRST
    {
        return Ok(None);
    }
    let shift = buf.ins(shift_ref);
    if shift.op() != IrOp::BSHL || shift.t.base() != IrType::I64 {
        return Ok(None);
    }
    let (sum_ref, k_ref) = (shift.ref1(), shift.ref2());
    if sum_ref.is_const() || sum_ref < IrRef::FIRST {
        return Ok(None);
    }
    let sum = buf.ins(sum_ref);
    if sum.op() != IrOp::ADD || sum.t.base() != IrType::I64 {
        return Ok(None);
    }
    let (a, b) = (sum.ref1(), sum.ref2());
    let matched = hoisted.iter().find_map(|&(bp, io, kr, shifted)| {
        if bp != base_ptr || kr != k_ref {
            return None;
        }
        if a == io {
            Some((shifted, b))
        } else if b == io {
            Some((shifted, a))
        } else {
            None
        }
    });
    let Some((shifted, var)) = matched else {
        return Ok(None);
    };
    let var_shift = emit_copy(buf, opt, state, (IrOp::BSHL, IrType::I64), var, k_ref.0)?;
    let addr = emit_copy(buf, opt, state, (IrOp::ADD, IrType::PTR), shifted, var_shift.0)?;
    Ok(Some(addr))
}

/// A preheader slot reserved for `ADD(CONV first int.i64, step)` in `opt::narrow`.
struct WideCounterInit {
    slot: IrRef,
    first_i64: IrRef,
    step: IrRef,
}

/// Prepare initial values and invariant limits for simple counters, including those
/// without a bound from `bound_counters` (e.g. a computed string length).
fn preheader_wide_counters(
    buf: &mut IrBuf,
    invar: IrRef,
    loopmap: &[SnapEntry],
    effects: PreRollEffects,
    counters: &[Induction],
) -> Result<Vec<WideCounterInit>, LoopError> {
    let mode = conv_mode(IrType::INT, IrType::I64);
    let carried = |r| loop_slots(loopmap).any(|e| e.value() == r);
    let update = |buf: &IrBuf, r| {
        let ins = buf.ins(r);
        if ins.t.base() != IrType::INT || !matches!(ins.op(), IrOp::ADD | IrOp::ADDOV) {
            return None;
        }
        if buf.op(ins.ref2()) == IrOp::KINT {
            Some((ins.ref1(), buf.payload(ins.ref2()) as i64))
        } else if buf.op(ins.ref1()) == IrOp::KINT {
            Some((ins.ref2(), buf.payload(ins.ref1()) as i64))
        } else {
            None
        }
    };
    let mut inits = Vec::new();
    for entry in loop_slots(loopmap) {
        let last = entry.value();
        if last < IrRef::FIRST || last >= invar {
            continue;
        }
        let Some((first, step)) = update(buf, last) else {
            continue;
        };
        // The last step of a strip-unrolled loop need not read the SLOAD directly.
        // Follow the whole chain to the slot's own header: `j = i + k` is not an
        // update of j. Only the last step supplies narrow's initial value.
        let mut header = first;
        while let Some((base, _)) = update(buf, header) {
            header = base;
        }
        if step == 0 || narrow::header_slot(buf, header) != Some(entry.slot()) || carried(first) {
            continue;
        }
        let Some(first_i64) = (first.0 + 1..invar.0).map(IrRef).find(|&r| {
            let ins = buf.ins(r);
            ins.op() == IrOp::CONV && ins.op1 == first.0 && ins.op2 == mode && !carried(r)
        }) else {
            continue;
        };
        let step = buf.ki64(step)?;
        let slot = buf.emit(IrOp::NOP, IrType::NIL, 0, 0)?;
        inits.push(WideCounterInit { slot, first_i64, step });

        let limit = counters.iter().find(|ind| ind.counter.last == last).map(|ind| ind.limit).or_else(|| {
            (last.0 + 1..invar.0).map(IrRef).find_map(|r| {
                let c = buf.ins(r);
                if !matches!(c.op(), IrOp::LT | IrOp::LE | IrOp::GT | IrOp::GE) {
                    return None;
                }
                if c.ref1() == last {
                    Some(c.ref2())
                } else {
                    (c.ref2() == last).then(|| c.ref1())
                }
            })
        });
        if let Some(limit) = limit
            && limit >= IrRef::FIRST
            && limit < invar
            && buf.ty(limit).base() == IrType::INT
            && pre_roll_invariant(buf, invar, loopmap, effects, limit, 4)
            && !(buf.op(limit) == IrOp::CONV
                && buf.ins(limit).op2 == conv_mode(IrType::I64, IrType::INT))
        {
            ensure_i64_conv(buf, limit)?;
        }
    }
    Ok(inits)
}

/// Load forwarding and body CSE can discover carried refs not listed in the loop
/// snapshot. Keep the synthetic ADD out of body CSE until PHIs are known: it computes
/// only the first iteration's value and has no body copy to carry around the loop.
fn finish_wide_counters(buf: &mut IrBuf, inits: &[WideCounterInit]) {
    let mut changed = false;
    for &WideCounterInit { slot, first_i64, step } in inits {
        let conv = buf.ins(first_i64);
        if !conv.t.is_phi() && !buf.ty(conv.ref1()).is_phi()
            && let Some(init) = buf.ins_mut(slot)
        {
            *init = IrIns::new(IrOp::ADD, IrType::I64, first_i64.0, step.0);
            changed = true;
        }
    }
    if changed {
        buf.rebuild_chains();
    }
}

/// True for the loads the memory optimiser forwards (`FLOAD`, `ALOAD`, `ILOAD`, `XLOAD`).
const fn memory_load(op: IrOp) -> bool {
    matches!(op, IrOp::FLOAD | IrOp::ALOAD | IrOp::ILOAD | IrOp::XLOAD)
}

/// The pre-roll allocations a generator image slot carries around the loop (jit-ir.md
/// §11.4), with every value stored into them at a constant location and their iterators'
/// sequences, transitively: an image store's value (or the allocation it boxes) whose body
/// copy is another allocation. An exit at the loop head or in the body may rebuild the
/// previous iteration's objects from these refs once the allocations sink, so they need
/// `PHI`s like loop snapshot slots.
fn image_carried(buf: &IrBuf, state: &Unroll) -> Vec<IrRef> {
    let invar = state.invar;
    let inner = |r: IrRef| {
        if !r.is_const() && buf.op(r) == IrOp::BOX {
            buf.ins(r).ref1()
        } else {
            r
        }
    };
    let pre_roll_alloc =
        |r: IrRef| !r.is_const() && r >= IrRef::FIRST && r < invar && buf.op(r).is_sinkable();
    let mut work: Vec<IrRef> = (IrRef::FIRST.0..invar.0)
        .map(IrRef)
        .filter_map(|r| {
            let ins = buf.ins(r);
            crate::ir::sunk::image_slot(buf, ins)?;
            let alloc = inner(ins.ref2());
            (pre_roll_alloc(alloc) && IrRef(state.sub(alloc.0)) > invar).then_some(alloc)
        })
        .collect();
    let mut out: Vec<IrRef> = Vec::new();
    while let Some(r) = work.pop() {
        if out.contains(&r) {
            continue;
        }
        out.push(r);
        if !pre_roll_alloc(r) {
            continue;
        }
        if buf.op(r) == IrOp::NEWITER {
            work.push(buf.ins(r).ref1());
        }
        if buf.op(r) == IrOp::NEWMETHOD {
            work.push(buf.ins(r).ref2());
        }
        if buf.op(r) == IrOp::NEWDICT
            && let Some(fields) = crate::ir::sunk::dict_fields(buf, buf.ins(r))
        {
            work.extend(fields.into_iter().map(|(_, v)| v).filter(|v| !v.is_const()));
        }
        for s in (r.0 + 1..invar.0).map(IrRef) {
            if let Some((owner, _)) = crate::ir::sunk::store_target(buf, buf.ins(s))
                && owner == r
            {
                let value = buf.ins(s).ref2();
                if !value.is_const() {
                    work.push(value);
                    if pre_roll_alloc(inner(value)) {
                        work.push(inner(value));
                    }
                }
            }
        }
    }
    out
}

/// The carried allocation a body `UNBOX` of a carried box reads (jit-ir.md §11.4): `UNBOX p`
/// of type `t` where `p` is a pre-roll `BOX a` with the `PHI` flag (in the body the previous
/// iteration's box) and `a` a pre-roll allocation of type `t` gives `a`, carried too: in the
/// first iteration `p` boxes `a`, in later ones the previous body copy of `p` boxes the body
/// copy of `a` (checked when the body is complete). The unbox's type guard holds on a box
/// of an allocation of its type.
/// The carried `i64` a body `CONV int.i64` of a carried `CONV raw.int` reads: if `p` is a
/// pre-roll `CONV raw.int` with the `PHI` flag where `raw` is an `i64` (or `CONV narrow.i64`
/// of the same narrow operand), carrying `raw` directly avoids shifting `<< 17` and `>> 17`
/// across every loop iteration. Checked once the body is complete (analogous to
/// [`carried_unbox`]).
fn carried_int_i64(
    buf: &IrBuf,
    invar: IrRef,
    (op, t): (IrOp, IrType),
    op1: u16,
    op2: u16,
) -> Option<IrRef> {
    use crate::ir::ops::{conv_dst, conv_mode, conv_src};
    let int_val = IrRef(op1);
    if op != IrOp::CONV
        || t.base() != IrType::I64
        || op2 != conv_mode(IrType::INT, IrType::I64)
        || int_val.is_const()
        || int_val >= invar
        || int_val < IrRef::FIRST
    {
        return None;
    }
    if !has(buf, int_val, IrType::PHI) || buf.op(int_val) != IrOp::CONV {
        return None;
    }
    let ins = buf.ins(int_val);
    if ins.t.is_guard() || conv_dst(ins.op2).base() != IrType::INT {
        return None;
    }
    let src = ins.ref1();
    if src.is_const() || src >= invar || src < IrRef::FIRST {
        return None;
    }
    let src_ty = conv_src(ins.op2).base();
    if src_ty == IrType::I64 {
        return Some(src);
    }
    if matches!(src_ty, IrType::I32 | IrType::U32 | IrType::U16 | IrType::U8) {
        let wide_mode = conv_mode(src_ty, IrType::I64);
        for raw in (src.0 + 1)..invar.0 {
            let cand = IrRef(raw);
            let c = buf.ins(cand);
            if c.op() == IrOp::CONV && c.op1 == src.0 && c.op2 == wide_mode {
                return Some(cand);
            }
        }
    }
    None
}

fn carried_unbox(
    buf: &IrBuf,
    invar: IrRef,
    (op, t): (IrOp, IrType),
    op1: u16,
    op2: u16,
) -> Option<IrRef> {
    let boxed = IrRef(op1);
    if op != IrOp::UNBOX || op2 != 0 || boxed.is_const() || boxed >= invar || boxed < IrRef::FIRST {
        return None;
    }
    if !has(buf, boxed, IrType::PHI) || buf.op(boxed) != IrOp::BOX {
        return None;
    }
    let alloc = buf.ins(boxed).ref1();
    let fits = !alloc.is_const()
        && alloc < invar
        && buf.op(alloc).is_sinkable()
        && buf.ty(alloc).base() == t.base();
    fits.then_some(alloc)
}

/// Verify the whole recorded group, not just its last snapshot. A checked `current + step`
/// alone is *not* a yielded item: it may be the past-the-end value. A positive count and
/// the matching decrement establish that the old current was consumed.
fn range_items(buf: &IrBuf, invar: IrRef, iterator: IrRef) -> Option<Vec<(IrRef, IrRef)>> {
    let mut current = IrRef::NONE_OPERAND;
    let mut step = IrRef::NONE_OPERAND;
    let mut remaining = IrRef::NONE_OPERAND;
    let mut has_next = false;
    let mut advancing = false;
    let mut yielded = Vec::new();
    for r in (IrRef::FIRST.0..invar.0).map(IrRef) {
        let ins = buf.ins(r);
        match ins.op() {
            IrOp::CALLG | IrOp::CALLS | IrOp::XSTORE => return None,
            IrOp::FLOAD if ins.ref1() == iterator && ins.t.base() == IrType::INT => {
                match Field::from_u16(ins.op2) {
                    Some(Field::RangeItCurrent) => current = r,
                    Some(Field::RangeItStep) => step = r,
                    Some(Field::RangeItRemaining) => {
                        remaining = r;
                        has_next = false;
                    }
                    _ => {}
                }
            }
            IrOp::GT if ins.t.is_guard()
                && ins.ref1() == remaining
                && narrow::integer_constant(buf, ins.ref2()) == Some(0) =>
            {
                has_next = true;
            }
            IrOp::FSTORE => {
                let addr = buf.ins(ins.ref1());
                let field = Field::from_u16(addr.op2);
                if !matches!(field, Some(
                    Field::RangeItCurrent | Field::RangeItRemaining | Field::RangeItStep
                )) {
                    continue;
                }
                if addr.op() != IrOp::FREF || addr.ref1() != iterator {
                    return None; // a different SSA object may alias the iterator
                }
                let value = ins.ref2();
                match field {
                    Some(Field::RangeItCurrent) if has_next && !advancing => {
                        let add = buf.ins(value);
                        if add.op() != IrOp::ADDOV
                            || !add.t.is_guard()
                            || add.t.base() != IrType::INT
                            || !((add.ref1() == current && add.ref2() == step)
                                || (add.ref2() == current && add.ref1() == step))
                        {
                            return None;
                        }
                        yielded.push((current, r));
                        current = value;
                        advancing = true;
                    }
                    Some(Field::RangeItRemaining) if advancing
                        && narrow::index_shift(buf, value) == Some((remaining, -1)) =>
                    {
                        remaining = value;
                        advancing = false;
                        has_next = false;
                    }
                    _ => return None,
                }
            }
            _ => {}
        }
    }
    (!advancing && !yielded.is_empty()).then_some(yielded)
}

/// The pre-roll's `current + step` advances of the range iterators the loop steps in place (the
/// same iterator object every iteration, a chain [`range_items`] accepts), whose body copies
/// cannot overflow: proved by one guard per iterator, under the loop snapshot and before
/// `LOOP`, that the end the chain runs to, `current + remaining * step` of its first loads
/// (in `i64`, which a fast `range_iterator` keeps it in), is an immediate int. Every advance
/// yields a value between the first `current` and that end (the remaining count only goes
/// down, by one per advance, behind its `remaining > 0` guard), so the body advances as plain
/// `ADD`s, without an overflow branch per item.
///
/// # Errors
/// The buffer is full.
fn range_advances(buf: &mut IrBuf, invar: IrRef, loopmap: &[SnapEntry]) -> Result<Vec<IrRef>, IrError> {
    let mut advances = Vec::new();
    let mut seen: Vec<IrRef> = Vec::new();
    for r in (IrRef::FIRST.0..invar.0).map(IrRef) {
        let ins = buf.ins(r);
        let iterator = ins.ref1();
        if ins.op() != IrOp::FLOAD
            || ins.op2 != Field::RangeItCurrent as u16
            || ins.t.base() != IrType::INT
            || seen.contains(&iterator)
        {
            continue;
        }
        seen.push(iterator);
        if !narrow::fixed_slot(buf, loopmap, iterator) {
            continue;
        }
        let Some(items) = range_items(buf, invar, iterator) else { continue };
        // The entry values: the first loads, before any of the chain's stores.
        let first = |field: Field| {
            (IrRef::FIRST.0..invar.0).map(IrRef).find(|&at| {
                let load = buf.ins(at);
                load.op() == IrOp::FLOAD
                    && load.ref1() == iterator
                    && load.op2 == field as u16
                    && load.t.base() == IrType::INT
            })
        };
        let (Some(step), Some(remaining)) = (first(Field::RangeItStep), first(Field::RangeItRemaining)) else {
            continue;
        };
        let wide = conv_mode(IrType::INT, IrType::I64);
        let current = buf.cse(IrOp::CONV, IrType::I64, r.0, wide)?;
        let step = buf.cse(IrOp::CONV, IrType::I64, step.0, wide)?;
        let remaining = buf.cse(IrOp::CONV, IrType::I64, remaining.0, wide)?;
        let span = buf.cse(IrOp::MUL, IrType::I64, remaining.0, step.0)?;
        let end = buf.cse(IrOp::ADD, IrType::I64, current.0, span.0)?;
        let max = buf.ki64(abi::Value::INT_MAX)?;
        buf.emit(IrOp::LE, IrType::NIL.guarded(), end.0, max.0)?;
        let min = buf.ki64(abi::Value::INT_MIN)?;
        buf.emit(IrOp::GE, IrType::NIL.guarded(), end.0, min.0)?;
        advances.extend(items.iter().map(|&(_, store)| buf.ins(store).ref2()));
    }
    Ok(advances)
}

/// A rotated header slot must carry a consumed item, not just an affine expression
/// over a range state load. All accepted bounds belong to this one invariant iterator.
fn closed_range_bounds(
    buf: &IrBuf,
    invar: IrRef,
    loopmap: &[SnapEntry],
) -> (Vec<RangeBound>, Vec<(IrRef, IrRef)>) {
    let Some(iterator) = buf.range_bounds().first().map(|b| b.iterator) else {
        return (Vec::new(), Vec::new());
    };
    if iterator == IrRef::NONE_OPERAND || !narrow::fixed_slot(buf, loopmap, iterator) {
        return (Vec::new(), Vec::new());
    }
    let Some(items) = range_items(buf, invar, iterator) else {
        return (Vec::new(), Vec::new());
    };
    let bounds = buf.range_bounds().iter().copied().filter(|bound| {
        if bound.iterator != iterator {
            return false;
        }
        if items.iter().any(|&(value, _)| value == bound.current) {
            return true;
        }
        let Some(slot) = narrow::header_slot(buf, bound.current) else {
            return false;
        };
        loopmap.iter().any(|e| {
            if e.is_store() || e.is_frame() || e.slot() != slot {
                return false;
            }
            let value = e.value();
            let value = if buf.op(value) == IrOp::BOX {
                buf.ins(value).ref1()
            } else {
                value
            };
            items.last().is_some_and(|&(last, _)| value == last)
        })
    }).collect();
    (bounds, items)
}

fn int_index(buf: &IrBuf, index: IrRef) -> Option<IrRef> {
    let ins = buf.ins(index);
    (ins.op() == IrOp::CONV && ins.op2 == conv_mode(IrType::INT, IrType::I64))
        .then(|| ins.ref1())
}

/// The `(length, index)` an unsigned index check `r` compares: `ABC len i`, or `ULT i K` against
/// a constant `K` (a JavaScript array index below `2^32 - 1`), which is `ABC K i`.
fn index_check(buf: &IrBuf, r: IrRef) -> Option<(IrRef, IrRef)> {
    let ins = buf.ins(r);
    match ins.op() {
        IrOp::ABC => Some((ins.ref1(), ins.ref2())),
        IrOp::ULT
            if ins.t.is_guard()
                && ins.ref2().is_const()
                && buf.ty(ins.ref2()).base() == IrType::I64
                && buf.ty(ins.ref1()).base() == IrType::I64 =>
        {
            Some((ins.ref2(), ins.ref1()))
        }
        _ => None,
    }
}

/// A scalar index proof may only be used after the guard admitting its phase of a strip. It
/// covers the copies of the pre-roll `ABC len index` (and of `GE index 0`), `index` being
/// `CONV key` for an `int` key.
struct InductionIndex {
    index: IrRef,
    len: IrRef,
    after: IrRef,
}

/// Prove `ABC len i` for the copied iterations of a monotone counter. A successful pre-roll
/// includes the original `ABC` and `last < limit` (or `last > limit` when descending; `<=`
/// and `>=` for an inclusive phase). In the body, the index is the value from the last
/// successful back edge, not the newly computed update that might fail its loop condition.
///
/// An index is a phase base plus a constant shift, or for an ascending counter its
/// [`narrow::terms`]: `scale * base + offset` (plus a loop-invariant addend) through checked
/// arithmetic, or the arms of a `SELECT`, each one such term or a constant. A body base exceeds
/// its pre-roll value, so the pre-roll's own successful `ABC` of an index of one arm bounds its
/// copies below; an arm of a `SELECT` is bounded below by its least base instead. Above,
/// `scale * limit` plus the addend and the largest reach is guarded against the length, and a
/// constant arm by itself.
fn induction_range_bounds(
    buf: &mut IrBuf,
    invar: IrRef,
    loopmap: &[SnapEntry],
    phases: &[Induction],
) -> Result<Vec<InductionIndex>, IrError> {
    // One pair of endpoint guards per (counter, limit, length, scale, addend), not per access.
    struct Endpoints {
        phase: Induction,
        len: IrRef,
        scale: i64,
        inv: Option<(IrRef, i64)>,
        /// The least offset and its index.
        low: i64,
        low_index: IrRef,
        /// The largest index, relative to `scale * limit` and the addend, plus one.
        high: i64,
        /// Every index is a base or checked arithmetic on one: exact in every iteration.
        exact: bool,
    }
    /// What one `ABC` needs: a group's endpoints, or a constant arm below the length.
    enum Member {
        Counted { phase: Induction, scale: i64, inv: Option<(IrRef, i64)>, low: i64, high: i64, exact: bool },
        Constant(i64),
    }
    let mut groups = Vec::<Endpoints>::new();
    // The largest constant arm per length.
    let mut constants = Vec::<(IrRef, i64)>::new();
    let mut covered = Vec::new();
    // The lower-end guards of descending indices, one per (value, limit, reach).
    let mut descending = Vec::new();
    if phases.is_empty() {
        return Ok(covered);
    }
    for r in (IrRef::FIRST.0..invar.0).map(IrRef) {
        let Some((len, index)) = index_check(buf, r) else {
            continue;
        };
        let Some(key) = int_index(buf, index) else {
            if buf.ins(r).op() == IrOp::ABC
                && let Some(after) = descending_index(buf, invar, loopmap, phases, r, &mut descending)?
            {
                covered.push(InductionIndex { index, len, after });
            }
            continue;
        };
        let admitted = |base| narrow::admitted(phases, base, r);
        let shifted = admitted(key).map(|p| (p, 0)).or_else(|| {
            let (base, shift) = narrow::index_shift(buf, key)?;
            Some((admitted(base)?, shift))
        });
        let members: Option<Vec<Member>> = if let Some((phase, shift)) = shifted {
            let inclusive = i64::from(phase.inclusive);
            // Descending, the lower end is the least shift past an inclusive limit.
            let low = if phase.counter.step > 0 { shift } else { shift - inclusive };
            let exact = admitted(key).is_some() || buf.ty(key).is_guard();
            Some(vec![Member::Counted { phase, scale: 1, inv: None, low, high: shift + inclusive, exact }])
        } else {
            let ascending = |x| admitted(x).is_some_and(|p| p.counter.step > 0);
            narrow::terms(buf, key, ascending, |x| narrow::invariant_value(buf, loopmap, x))
                .and_then(|terms| {
                    terms
                        .iter()
                        .map(|&t| {
                            let Some(_) = t.base else {
                                return (t.offset >= 0).then_some(Member::Constant(t.offset));
                            };
                            let phase = narrow::term_phase(phases, t, r)?;
                            if t.selected && t.inv.is_some() {
                                return None;
                            }
                            let inclusive = i64::from(phase.inclusive);
                            Some(Member::Counted {
                                phase,
                                scale: t.scale,
                                inv: t.inv,
                                low: t.offset,
                                high: t.offset + 1 - t.scale + t.scale * inclusive,
                                exact: !t.selected,
                            })
                        })
                        .collect()
                })
        };
        let Some(members) = members.filter(|m| !m.is_empty()) else {
            if let Some(after) = descending_index(buf, invar, loopmap, phases, r, &mut descending)? {
                covered.push(InductionIndex { index, len, after });
            }
            continue;
        };
        let fails = |m: &Member| match *m {
            Member::Constant(_) => false,
            Member::Counted { phase, scale, inv, low, high, .. } => {
                let tests_len = inv.is_none() && narrow::exact_wide(buf, phase.limit) == Some(len);
                -low > abi::Value::INT_MAX
                    || (phase.counter.step > 0 && tests_len && (scale > 1 || high > 0))
                    || (phase.counter.step < 0
                        && narrow::integer_constant(buf, phase.limit).is_some_and(|k| k + 1 + low < 0))
            }
        };
        // A known endpoint guard would always fail.
        if members.iter().any(fails) || !narrow::invariant_length(buf, invar, loopmap, len) {
            continue;
        }
        let mut after = IrRef::NONE_OPERAND;
        for member in members {
            match member {
                Member::Constant(k) => match constants.iter_mut().find(|(l, _)| *l == len) {
                    Some((_, most)) => *most = (*most).max(k),
                    None => constants.push((len, k)),
                },
                Member::Counted { phase, scale, inv, low, high, exact } => {
                    after = after.max(phase.guard);
                    if let Some(g) = groups.iter_mut().find(|g| {
                        g.len == len
                            && g.scale == scale
                            && g.inv == inv
                            && g.phase.counter.last == phase.counter.last
                            && g.phase.limit == phase.limit
                    }) {
                        if low < g.low {
                            g.low = low;
                            g.low_index = index;
                        }
                        g.high = g.high.max(high);
                        g.exact &= exact;
                    } else {
                        groups.push(Endpoints { phase, len, scale, inv, low, low_index: index, high, exact });
                    }
                }
            }
        }
        covered.push(InductionIndex { index, len, after });
    }

    let wide = conv_mode(IrType::INT, IrType::I64);
    for Endpoints { phase, len, scale, inv, low, low_index, high, exact } in groups {
        let Induction { counter, limit, .. } = phase;
        let ascending = counter.step > 0;
        let mut members = [IrRef::NONE_OPERAND; 8];
        if ascending {
            // A body base exceeds its pre-roll value: an exact index exceeds the one its
            // pre-roll ABC checked. Otherwise every admitted base is >= the closing counter in
            // the pre-roll, so `last >= ceil(-low / scale)` bounds them all; this lower bound
            // is mathematical even for a plain negative shift.
            let floor = (-low + scale - 1).div_euclid(scale);
            let bases = [counter.first, counter.last, low_index];
            let known = (scale == 1 && low == 0 && narrow::dominated_nonnegative(buf, invar, bases))
                || (floor <= 0 && narrow::bases_nonnegative(buf, invar, counter));
            if !exact && !known {
                let floor = buf.kint(floor)?;
                members[0] = buf.emit(IrOp::GE, IrType::NIL.guarded(), counter.last.0, floor.0)?;
            }
            // base <= limit - 1 + inclusive, so scale * base + offset < scale * limit + high.
            // Both are 47-bit operands; compute the endpoint in i64, never as a potentially
            // wrapping guest int. If the loop tests the length itself, high <= 0 is already
            // covered.
            if inv.is_some() || narrow::exact_wide(buf, limit) != Some(len) {
                let mut upper = if let Some(k) = narrow::integer_constant(buf, limit) {
                    buf.ki64(k * scale + high)?
                } else {
                    let mut upper = buf.cse(IrOp::CONV, IrType::I64, limit.0, wide)?;
                    if scale != 1 {
                        let scale = buf.ki64(scale)?;
                        upper = buf.cse(IrOp::MUL, IrType::I64, upper.0, scale.0)?;
                    }
                    if high != 0 {
                        let delta = buf.ki64(high)?;
                        upper = buf.cse(IrOp::ADD, IrType::I64, upper.0, delta.0)?;
                    }
                    upper
                };
                if let Some((inv, factor)) = inv {
                    let mut addend = buf.cse(IrOp::CONV, IrType::I64, inv.0, wide)?;
                    if factor != 1 {
                        let factor = buf.ki64(factor)?;
                        addend = buf.cse(IrOp::MUL, IrType::I64, addend.0, factor.0)?;
                    }
                    upper = buf.cse(IrOp::ADD, IrType::I64, upper.0, addend.0)?;
                }
                members[1] = buf.emit(IrOp::ULE, IrType::NIL.guarded(), upper.0, len.0)?;
            }
        } else {
            // Every pre-roll phase precedes every copied phase. The successful ABC of
            // the largest shift therefore covers all their upper ends. base > limit gives
            // base + low >= limit + 1 + low (base >= limit past an inclusive limit, which
            // `low` counts in); guard this before relying on a plain shift.
            let floor = -1 - low;
            if !limit.is_const() && floor > abi::Value::INT_MIN {
                let floor = buf.kint(floor)?;
                members[0] = buf.emit(IrOp::GE, IrType::NIL.guarded(), limit.0, floor.0)?;
            }
        }
        if members.iter().any(|&m| m != IrRef::NONE_OPERAND) {
            buf.add_range_bound(RangeBound {
                iterator: IrRef::NONE_OPERAND, len,
                current: int_index(buf, low_index).expect("integer endpoint"),
                shift: 0, ascending, members,
            });
        }
    }
    // A constant arm `k` is in range below a length above it.
    for (len, k) in constants {
        let upper = buf.ki64(k + 1)?;
        buf.emit(IrOp::ULE, IrType::NIL.guarded(), upper.0, len.0)?;
    }
    Ok(covered)
}

/// `(value, base, c)` for an index `value - base + c`: `CONV` of an immediate-int `SUB` or
/// `SUBOV` (checked or exact) of two values, under direct immediate-int updates by constants,
/// or the same in `i64` of two converted ints, maybe plus a constant.
fn falling(buf: &IrBuf, index: IrRef) -> Option<(IrRef, IrRef, i64)> {
    if let Some(mut key) = int_index(buf, index) {
        let mut c = 0_i64;
        for _ in 0..4 {
            let ins = buf.ins(key);
            if ins.t.base() == IrType::INT && matches!(ins.op(), IrOp::SUB | IrOp::SUBOV) && !ins.ref2().is_const() {
                return Some((ins.ref1(), ins.ref2(), c));
            }
            let (next, delta) = narrow::int_delta(buf, key)?;
            c = c.checked_add(delta)?;
            key = next;
        }
        return None;
    }
    let outer = buf.ins(index);
    let (difference, c) = if outer.op() == IrOp::ADD && outer.t.base() == IrType::I64 {
        if !outer.ref2().is_const() || buf.op(outer.ref2()) != IrOp::KI64 {
            return None;
        }
        (outer.ref1(), buf.payload(outer.ref2()) as i64)
    } else {
        (index, 0)
    };
    let ins = buf.ins(difference);
    if ins.op() != IrOp::SUB || ins.t.base() != IrType::I64 {
        return None;
    }
    Some((int_index(buf, ins.ref1())?, int_index(buf, ins.ref2())?, c))
}

/// Proves the copies of the pre-roll `ABC len index` at `r` for an index that falls as an
/// ascending counter rises: `index = value - base + c` ([`falling`]), `value` loop-invariant,
/// `base` a strip base of an ascending counter (`s[last - i]`). Returns the guard after which the copies may go, or
/// `None` when the index is no such one.
///
/// A body base exceeds its pre-roll value, so a copy's index is at most the one the pre-roll
/// `ABC` checked: below the length. Above zero: a base `b` admitted by `b < limit` (or `<=`)
/// is at most `limit - 1 + inclusive`; the subtrahend may be another admitted base `b + d` of
/// the same strip (exact immediate-int updates), which reaches further. One preheader guard
/// `value + c + d + 1 - inclusive >= limit` in `i64` then keeps every copy nonnegative. It may
/// fail where no iteration's check would (a loop that leaves early), never the other way.
fn descending_index(
    buf: &mut IrBuf,
    invar: IrRef,
    loopmap: &[SnapEntry],
    phases: &[narrow::Induction],
    r: IrRef,
    guards: &mut Vec<((IrRef, IrRef, i64), IrRef)>,
) -> Result<Option<IrRef>, IrError> {
    let Some((value, base, c)) = falling(buf, buf.ins(r).ref2()) else { return Ok(None) };
    let ascending = |b| narrow::admitted(phases, b, r).filter(|p| p.counter.step > 0);
    if !narrow::invariant_value(buf, loopmap, value) || ascending(base).is_none() {
        return Ok(None);
    }
    // The admitted base reaching furthest: `base` itself or `base + d`.
    let mut best = None;
    for phase in phases.iter().filter(|p| p.guard < r && p.counter.step > 0) {
        let Some(d) = narrow::offset_from(buf, phase.base, base) else { continue };
        let reach = c + d - i64::from(phase.inclusive);
        if best.is_none_or(|(_, most)| reach > most) {
            best = Some((*phase, reach));
        }
    }
    let Some((phase, reach)) = best else { return Ok(None) };
    let Some(k) = reach.checked_add(1).filter(|k| k.unsigned_abs() <= 1 << 62) else { return Ok(None) };
    let limit_type = buf.ty(phase.limit).base();
    if narrow::integer_constant(buf, phase.limit).is_none() && limit_type != IrType::INT && limit_type != IrType::I64 {
        return Ok(None);
    }
    let key = (value, phase.limit, k);
    if guards.iter().any(|&(other, _)| other == key) {
        return Ok(Some(phase.guard));
    }
    let wide = conv_mode(IrType::INT, IrType::I64);
    let mut lower = buf.cse(IrOp::CONV, IrType::I64, value.0, wide)?;
    if k != 0 {
        let k = buf.ki64(k)?;
        lower = buf.cse(IrOp::ADD, IrType::I64, lower.0, k.0)?;
    }
    let limit = match narrow::integer_constant(buf, phase.limit) {
        Some(n) => buf.ki64(n)?,
        None if limit_type == IrType::INT => buf.cse(IrOp::CONV, IrType::I64, phase.limit.0, wide)?,
        None => phase.limit,
    };
    let guard = buf.emit(IrOp::GE, IrType::NIL.guarded(), lower.0, limit.0)?;
    guards.push((key, guard));
    debug_assert!(guard >= invar);
    Ok(Some(phase.guard))
}

/// The range endpoints proved in the pre-roll cover the copied index (including its
/// checked shift), against the very same length. An item from this group may only be used
/// after its successful step: an eventual exhaustion exit cannot justify an earlier access.
fn range_bounded(
    buf: &IrBuf,
    bounds: &[RangeBound],
    items: &[(IrRef, IrRef)],
    induction: &[InductionIndex],
    state: &Unroll,
    r: IrRef,
) -> bool {
    let ins = buf.ins(r);
    // A range bound's guard on the remaining count (its position 1) checks the entry state its
    // endpoints are computed from; the count only goes down after it.
    if ins.op() == IrOp::LE
        && ins.t.is_guard()
        && bounds.iter().any(|bound| bound.members[1] == r && state.sub(bound.len.0) == bound.len.0)
    {
        return true;
    }
    let index = match index_check(buf, r) {
        Some((_, index)) => index,
        None if ins.op() == IrOp::GE => ins.ref1(),
        None => return false,
    };
    let key = int_index(buf, index);
    let checks = |len| match index_check(buf, r) {
        Some((checked, _)) => checked == len,
        None => narrow::integer_constant(buf, ins.ref2()) == Some(0),
    };
    if induction.iter().any(|i| {
        i.index == index && r > i.after && checks(i.len) && state.sub(i.len.0) == i.len.0
    }) {
        return true;
    }
    bounds.iter().any(|bound| {
        if state.sub(bound.len.0) != bound.len.0 {
            return false;
        }
        // Only elide the guards themselves. Endpoint arithmetic shared with another list,
        // ordinary IR, or a snapshot still gets its normal substitution (DCE clears dead math).
        if bound.members[6..].contains(&r) {
            return true;
        }
        if !checks(bound.len) {
            return false;
        }
        let Some(key) = key else { return false };
        let item = |key| {
            (key == bound.current && narrow::header_slot(buf, key).is_some())
                || items.iter().any(|&(value, issued)| value == key && issued < r)
        };
        item(key) || narrow::index_shift(buf, key).is_some_and(|(base, delta)| {
            item(base) && (bound.shift.min(0)..=bound.shift.max(0)).contains(&delta)
        })
    })
}

/// The loop-carried wide int (`i64`, jit-ir.md §2.1) that the recorded `SLOAD val` `sload`
/// stands for in the body: the slot's value at the loop snapshot when that is an `i64` and the
/// pre-roll reads the load only through `unbox_wide` (the accumulator operand), whose copy
/// then is that value too. `None` otherwise (`forward_sload` decides; an `i64` is never
/// boxed with `BOX`).
fn wide_forward(buf: &IrBuf, sload: IrRef, invar: IrRef, loopmap: &[SnapEntry]) -> Option<IrRef> {
    let ir = buf.ins(sload);
    if ir.t.base() != IrType::VAL {
        return None;
    }
    let value = loopmap
        .iter()
        .find(|e| e.slot() == u32::from(ir.op1))?
        .value();
    if value.is_const() || buf.ty(value).base() != IrType::I64 {
        return None;
    }
    let only_unboxed = (sload.0 + 1..invar.0).map(IrRef).all(|r| {
        let user = buf.ins(r);
        let info = user.op().info();
        let uses = (info.op1 == Operand::Ref && user.op1 == sload.0)
            || (info.op2 == Operand::Ref && user.op2 == sload.0);
        !uses || (user.op() == IrOp::CALLN && user.op2 == UNBOX_WIDE.0)
    });
    only_unboxed.then_some(value)
}

/// When the body loads a slot again instead of forwarding its value.
#[derive(Clone, Copy)]
enum Reload {
    /// After a `CALLG` of the body: the slot may have been written in memory.
    Always,
    /// Only a slot the loop snapshot does not list, when the pre-roll has a `CALLG` (`true`):
    /// the pre-roll's load may predate a write in memory.
    Unlisted(bool),
}

/// The body value of the recorded `SLOAD` `sload`: the slot's value at the end of the
/// pre-roll (the loop snapshot's entry, adapted to the recorded type) or the pre-roll's load
/// itself; a new load as `reload` says.
fn forward_sload(
    buf: &mut IrBuf,
    opt: &mut Opt,
    sload: IrRef,
    t: IrType,
    loopmap: &[SnapEntry],
    reload: Reload,
) -> Result<IrRef, LoopError> {
    let ir = buf.ins(sload);
    let entry = loopmap.iter().find(|e| e.slot() == u32::from(ir.op1));
    let entry = match (reload, entry) {
        (Reload::Always, _) | (Reload::Unlisted(true), None) => {
            return Ok(buf.emit(IrOp::SLOAD, t, ir.op1, ir.op2)?);
        }
        // Unchanged in the whole iteration: the pre-roll's load is the value.
        (Reload::Unlisted(false), None) => return Ok(sload),
        (Reload::Unlisted(_), Some(entry)) => entry,
    };
    let value = entry.value();
    let have = buf.ty(value).base();
    let want = t.base();
    if have == want {
        return Ok(value);
    }
    if have == IrType::I64 {
        // A wide int: `BOX` does not take `i64` (jit-ir.md §2.1); only `wide_forward`'s shape
        // forwards it.
        return Err(LoopError::TypeInstability);
    }
    if want == IrType::VAL {
        if value.is_const() {
            let bits = buf.const_bits(value).ok_or(LoopError::TypeInstability)?;
            return Ok(buf.kval(bits)?);
        }
        return emitted(opt.emit(buf, IrOp::BOX, IrType::VAL, value.0, 0)?);
    }
    if have == IrType::VAL {
        return emitted(opt.emit(buf, IrOp::UNBOX, want.guarded(), value.0, 0)?);
    }
    Err(LoopError::TypeInstability)
}

/// The value of an emitted instruction; a guard that always fails is [`LoopError::GuardFails`].
const fn emitted(folded: Folded) -> Result<IrRef, LoopError> {
    match folded {
        Folded::Ref(r) => Ok(r),
        Folded::Drop => Ok(IrRef::NONE_OPERAND),
        Folded::Fail(_) => Err(LoopError::GuardFails),
    }
}

/// Copies snapshot `n` for the body (LuaJIT `loop_subst_snap`): its entries with substituted
/// refs, merged with `loopmap` (the loop snapshot's entries, or none after a `CALLG`) for the
/// loop frame's slots it does not list (those hold their value from the end of the pre-roll).
/// Frame markers and their data words are copied as they are (a function marker's function is
/// a constant; a generator marker's object is substituted); the loop map only completes the
/// loop frame, which ends below the first function marker's header words. A `SNAP_SYNC` snapshot restores nothing and is copied as is.
/// The copy is built in `nmap`, scratch the caller reuses across snapshots.
fn subst_snap(
    buf: &mut IrBuf,
    n: u32,
    loopmap: &[SnapEntry],
    state: &Unroll,
    fixed: Option<&LiveSets>,
    kept: &[u64],
    nmap: &mut Vec<SnapEntry>,
) -> Result<(), LoopError> {
    let osnap: SnapShot = buf.snaps()[n as usize];
    if osnap.is_sync() {
        buf.snapshot(osnap.pc, osnap.topslot, osnap.depth, osnap.flags, &[])?;
        return Ok(());
    }
    let omap = buf.snap_entries(n);
    // An absent fixed slot may be dead here, not merely unchanged since the
    // pre-roll. Do not resurrect its backedge value on this side exit.
    let row = fixed.and_then(|sets| {
        let pc = crate::ir::snap::root_pc(osnap.pc, &omap);
        sets.row_containing(pc).map(|row| (sets, row))
    });
    let keep = |entry: SnapEntry| -> Result<bool, LoopError> {
        let slot = entry.slot();
        if let Some((sets, row)) = row && slot < sets.framesize() {
            if !sets.needs_input(row, slot) { return Ok(false); }
            if !kept.is_empty() && kept[slot as usize / 64] & (1 << (slot % 64)) == 0 {
                // A genuinely needed input has no mapped SSA source. Neither the
                // pre-roll's stale binding nor the physical slot is proof here.
                return Err(LoopError::UnprovenLocal);
            }
        }
        Ok(true)
    };
    nmap.clear();
    let mut ln = 0;
    let mut in_loop_frame = true;
    for (index, &entry) in crate::ir::snap::records(omap) {
        if entry.is_frame() {
            if in_loop_frame {
                // The rest of the loop map up to the callee's header belongs to the loop
                // frame; at or above it, the slots are the call window's.
                // A generator marker's object is not on the value stack: every loop-map entry
                // is the loop frame's.
                let limit = if entry.is_gen() {
                    u32::MAX
                } else {
                    entry.slot().saturating_sub(FRAME_HEADER_SLOTS as u32)
                };
                while let Some(&loop_entry) = loopmap.get(ln)
                    && loop_entry.slot() < limit
                {
                    if keep(loop_entry)? { nmap.push(loop_entry); }
                    ln += 1;
                }
                ln = loopmap.len();
                in_loop_frame = false;
            }
            nmap.push(if entry.is_gen() {
                entry.with_value(IrRef(state.sub(entry.value().0)))
            } else {
                entry
            });
            if let Some(&data) = omap.get(index + 1) {
                nmap.push(data);
            }
            continue;
        }
        if in_loop_frame {
            while let Some(&loop_entry) = loopmap.get(ln)
                && loop_entry.slot() < entry.slot()
            {
                if keep(loop_entry)? { nmap.push(loop_entry); }
                ln += 1;
            }
            if loopmap.get(ln).is_some_and(|e| e.slot() == entry.slot()) {
                ln += 1;
            }
        }
        nmap.push(entry.with_value(IrRef(state.sub(entry.value().0))));
    }
    if row.is_some() {
        for &entry in &loopmap[ln..] {
            if keep(entry)? { nmap.push(entry); }
        }
    } else {
        nmap.extend_from_slice(&loopmap[ln..]);
    }
    let highest = crate::ir::snap::records(nmap)
        .take_while(|(_, entry)| !entry.is_gen())
        .filter(|(_, entry)| !entry.is_frame())
        .map(|(_, entry)| entry.slot() + 1)
        .max()
        .unwrap_or(0);
    let top = u16::try_from(highest)
        .unwrap_or(u16::MAX)
        .max(osnap.topslot);
    buf.snapshot(osnap.pc, top, osnap.depth, osnap.flags, nmap)?;
    Ok(())
}

/// Every ref a snapshot map uses: value entries, image entries and generator objects.
fn snapshot_refs(map: &[SnapEntry]) -> impl Iterator<Item = IrRef> + '_ {
    crate::ir::snap::records(map)
        .filter(|(_, entry)| !entry.is_frame() || entry.is_gen())
        .map(|(_, entry)| entry.value())
}

/// Emits or eliminates the collected `PHI`s (LuaJIT `loop_emit_phi`).
fn emit_phis(
    buf: &mut IrBuf,
    state: &mut Unroll,
    onsnap: usize,
    loopmap: &[SnapEntry],
    carried: &[IrRef],
) -> Result<(), LoopError> {
    let invar = state.invar;
    let mark = IrType::MARK;
    let phi = IrType::PHI;
    // Pass 1: invariants are redundant; values that are not simple recurrences may be.
    let mut passx = false;
    let mut kept = Vec::with_capacity(state.phis.len());
    for &lref in &state.phis {
        let rref = IrRef(state.sub(lref.0));
        if rref == lref || rref == IrRef::NONE_OPERAND {
            flag(buf, lref, 0, phi);
            continue;
        }
        kept.push(lref);
        let right = buf.ins(rref);
        if !(right.op1 == lref.0 || right.op2 == lref.0) {
            flag(buf, lref, mark, 0);
            passx = true;
        }
    }
    state.phis = kept;
    // Pass 2: values used by the body or its snapshots are not redundant.
    if passx {
        for r in (invar.0 + 1..buf.nins().0).rev() {
            let ir = buf.ins(IrRef(r));
            flag(buf, IrRef(ir.op2), 0, mark);
            flag(buf, IrRef(ir.op1), 0, mark);
            // A CARG reused from the pre-roll has no body instruction to mark its
            // operands: helper arguments are in op1, indexed barrier and probe args in op2.
            let chain = if ir.op().is_call() || ir.op() == IrOp::NEWDICT || ir.op() == IrOp::CARG {
                ir.op1
            } else if matches!(ir.op(), IrOp::ABAR | IrOp::DPROBE | IrOp::TPROBE) {
                ir.op2
            } else {
                continue;
            };
            if chain < invar.0 && chain >= REF_BIAS {
                let mut arg = buf.ins(IrRef(chain));
                while arg.op() == IrOp::CARG {
                    flag(buf, IrRef(arg.op2), 0, mark);
                    if arg.op1 < REF_BIAS {
                        break;
                    }
                    let next = IrRef(arg.op1);
                    flag(buf, next, 0, mark);
                    arg = buf.ins(next);
                }
            }
        }
        let mut refs: Vec<IrRef> = Vec::new();
        for n in onsnap..buf.snaps().len() {
            refs.clear();
            refs.extend(snapshot_refs(buf.snap_entries(n as u32)));
            for &r in &refs {
                flag(buf, r, 0, mark);
            }
        }
    }
    // Pass 3: variant slots without a corresponding SLOAD need PHIs too.
    for entry in loopmap {
        let mut r = entry.value();
        while !r.is_const() && IrRef(state.sub(r.0)) != r {
            flag(buf, r, 0, mark);
            if has(buf, r, phi) || is_pri(buf.ty(r)) {
                break;
            }
            state.candidate(buf, r)?;
            r = IrRef(state.sub(r.0));
            if r > invar {
                break;
            }
        }
    }
    // A previous iteration's virtual string may be restored before this iteration builds
    // its replacement. Carry each varying operand, just like a loop snapshot slot; carrying
    // the virtual result alone would leave the recipe pointing at pre-roll values.
    for entry in loopmap {
        let recipe = entry.value();
        if buf.op(recipe) != IrOp::VSTR {
            continue;
        }
        if let Some(args) = crate::ir::sunk::format_args(buf, buf.ins(recipe).ref1()) {
            for mut arg in args {
                while !arg.is_const() && state.sub(arg.0) != arg.0 {
                    flag(buf, arg, 0, mark);
                    if has(buf, arg, phi) || is_pri(buf.ty(arg)) {
                        break;
                    }
                    state.candidate(buf, arg)?;
                    arg = IrRef(state.sub(arg.0));
                    if arg > invar {
                        break;
                    }
                }
            }
        }
    }
    // Likewise a fused region's output that only snapshots read (`opt::bigfuse`, jit-ir.md
    // §2.1): the sink pass may leave it to exits, which compute it again from the region's
    // inputs, so an exit before the body's copy of the region needs the previous
    // iteration's inputs.
    for entry in loopmap {
        let output = entry.value();
        if output.is_const() || output >= invar {
            continue;
        }
        let copy = IrRef(state.sub(output.0));
        let Some(args) = crate::opt::bigfuse::carried_inputs(buf, output, copy) else {
            continue;
        };
        for mut arg in args {
            while !arg.is_const() && state.sub(arg.0) != arg.0 {
                flag(buf, arg, 0, mark);
                if has(buf, arg, phi) || is_pri(buf.ty(arg)) {
                    break;
                }
                state.candidate(buf, arg)?;
                arg = IrRef(state.sub(arg.0));
                if arg > invar {
                    break;
                }
            }
        }
    }
    // The objects a generator image slot carries and their contents ([`image_carried`]): an
    // exit may rebuild the previous iteration's, like a loop snapshot slot.
    // A guard before replacement must rebuild the previous iteration's bound receiver
    // or dictionary fields, even when the frame only carries the wrapper or dict.
    let mut recipe_inputs = Vec::new();
    for mut r in snapshot_refs(loopmap) {
        if buf.op(r) == IrOp::BOX {
            r = buf.ins(r).ref1();
        }
        if buf.op(r) == IrOp::NEWDICT
            && let Some(fields) = crate::ir::sunk::dict_fields(buf, buf.ins(r))
        {
            recipe_inputs.extend(fields.into_iter().map(|(_, v)| v));
        } else if buf.op(r) == IrOp::NEWMETHOD {
            recipe_inputs.push(buf.ins(r).ref2());
        }
    }
    for value in carried.iter().copied().chain(recipe_inputs) {
        let mut r = value;
        while !r.is_const()
            && IrRef(state.sub(r.0)) != r
            && IrRef(state.sub(r.0)) != IrRef::NONE_OPERAND
        {
            flag(buf, r, 0, mark);
            if has(buf, r, phi) || is_pri(buf.ty(r)) {
                break;
            }
            state.candidate(buf, r)?;
            r = IrRef(state.sub(r.0));
            if r > invar {
                break;
            }
        }
    }
    // Pass 4: a needed PHI makes the PHI its right operand refers to needed.
    while passx {
        passx = false;
        for &lref in &state.phis {
            if !has(buf, lref, mark) {
                let rref = IrRef(state.sub(lref.0));
                if has(buf, rref, mark) {
                    flag(buf, rref, 0, mark);
                    passx = true;
                }
            }
        }
    }
    // Pass 5: emit the needed PHIs, drop the others.
    for &lref in &state.phis {
        if has(buf, lref, mark) {
            flag(buf, lref, 0, mark | phi);
            continue;
        }
        let rref = IrRef(state.sub(lref.0));
        if rref > invar {
            flag(buf, rref, phi, 0);
        }
        let t = buf.ty(lref).base();
        buf.emit(IrOp::PHI, t, lref.0, rref.0)?;
    }
    Ok(())
}

/// Restores the trace to what the recorder left (LuaJIT `loop_undo`): everything from `LOOP`
/// on is removed, the loop snapshot is put back and the `PHI`/`MARK` flags are cleared.
fn loop_undo(buf: &mut IrBuf, invar: IrRef, looped: SnapShot, loopmap: &[SnapEntry]) {
    buf.rollback(invar);
    let restored = buf
        .snaps()
        .last()
        .is_some_and(|last| last.ins == invar && last.pc == looped.pc);
    if !restored {
        // The rollback dropped the loop snapshot with the body's (it covers `invar`): it
        // fits again, as it did before.
        let _ = buf.push_snapshot(looped, loopmap);
    }
    for r in IrRef::FIRST.0..invar.0 {
        flag(buf, IrRef(r), 0, IrType::PHI | IrType::MARK);
    }
}

#[cfg(test)]
mod tests;
