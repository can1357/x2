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
//!    loads CSE against the pre-roll, so they are hoisted out of the loop. Each recorded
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
//!
//! A loop-carried value whose type changes around the loop (a slot loaded as `int` that holds
//! a `float` at the back edge, a bool that flips) is a type instability (LuaJIT
//! `LJ_TRERR_TYPEINS`): Python has no implicit int/float representation change, so it is not
//! patched with a conversion. A body guard that can never hold (`LJ_TRERR_GFAIL`), too many
//! `PHI`s or inlined frames also fail. On failure the IR and snapshots are restored to what
//! the recorder left (`loop_undo`), and the trace stays a plain one that exits to the header.

use abi::FRAME_HEADER_SLOTS;

use crate::helpers::UNBOX_WIDE;
use crate::ir::{
    IrBuf, IrError, IrOp, IrRef, IrType, OpClass, Operand, REF_BIAS, SnapEntry, SnapShot,
};
use crate::opt::{Folded, Opt};

/// Most `PHI`s a loop may have (LuaJIT `LJ_MAX_PHI`).
pub const MAX_PHI: usize = 64;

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
    /// The IR buffer is full.
    Full,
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
            Self::Full => "trace too long",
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

/// Optimises the loop the recorder left in `buf` (module docs). On failure `buf` is exactly
/// as it was.
///
/// # Errors
/// Why the loop was left unoptimised.
pub fn optimize(buf: &mut IrBuf, opt: &mut Opt) -> Result<(), LoopError> {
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
    let result = unroll(buf, opt, invar, nsnap, &loopmap);
    if result.is_err() {
        loop_undo(buf, invar, looped, &loopmap);
    }
    result
}

/// Copy-substitutes the recorded iteration after `LOOP` and emits the `PHI`s.
fn unroll(
    buf: &mut IrBuf,
    opt: &mut Opt,
    invar: IrRef,
    nsnap: usize,
    loopmap: &[SnapEntry],
) -> Result<(), LoopError> {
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
    };
    let first_callg = (IrRef::FIRST.0..invar.0)
        .map(IrRef)
        .find(|&r| buf.op(r) == IrOp::CALLG);
    let has_callg = first_callg.is_some();
    buf.emit(IrOp::LOOP, IrType::NIL.guarded(), 0, 0)?;
    let mut after_callg = false;
    // Pre-roll `unbox_wide` calls whose body copy is the loop-carried `i64` ([`wide_forward`]).
    let mut elided: Vec<u16> = Vec::new();
    for ins in IrRef::FIRST.0..invar.0 {
        while osnap < nsnap - 1 && buf.snaps()[osnap].ins.0 <= ins {
            // After a `CALLG` the frame in memory is current: a snapshot there lists what the
            // trace changed since, and the loop snapshot's values may be stale.
            let merge = first_callg.is_none_or(|callg| buf.snaps()[osnap].ins <= callg);
            let fallback = if merge { loopmap } else { &[] };
            subst_snap(buf, osnap as u32, fallback, &state)?;
            osnap += 1;
        }
        let ir = buf.ins(IrRef(ins));
        let op = ir.op();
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
            if op == IrOp::CALLG {
                after_callg = true;
            }
            match opt.emit(buf, op, t, op1, op2)? {
                Folded::Ref(r) => r,
                Folded::Drop => IrRef::NONE_OPERAND,
                Folded::Fail(_) => return Err(LoopError::GuardFails),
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
            }
        }
    }
    let onsnap = nsnap;
    // The end of the body: the state back at the header, and the loop's poll.
    let back: Vec<SnapEntry> = loopmap
        .iter()
        .map(|e| e.with_value(IrRef(state.sub(e.value().0))))
        .collect();
    let snap = buf.snaps()[nsnap - 1];
    buf.snapshot(snap.pc, snap.topslot, 0, snap.flags, &back)?;
    buf.emit(IrOp::POLL, IrType::NIL.guarded(), 0, 0)?;
    emit_phis(buf, &mut state, onsnap, loopmap)
}

/// The loop-carried wide int (`i64`, jit-ir.md §2.1) that the recorded `SLOAD val` `sload`
/// stands for in the body: the slot's value at the loop snapshot when that is an `i64` and the
/// pre-roll reads the load only through `unbox_wide` (the recorder's `load_wide`), whose copy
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
fn subst_snap(
    buf: &mut IrBuf,
    n: u32,
    loopmap: &[SnapEntry],
    state: &Unroll,
) -> Result<(), LoopError> {
    let osnap: SnapShot = buf.snaps()[n as usize];
    if osnap.is_sync() {
        buf.snapshot(osnap.pc, osnap.topslot, osnap.depth, osnap.flags, &[])?;
        return Ok(());
    }
    let omap = buf.snap_entries(n).to_vec();
    let mut nmap = Vec::with_capacity(omap.len() + loopmap.len());
    let mut ln = 0;
    let mut in_loop_frame = true;
    let mut index = 0;
    while let Some(&entry) = omap.get(index) {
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
                    nmap.push(loop_entry);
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
            index += 2;
            continue;
        }
        if in_loop_frame {
            while let Some(&loop_entry) = loopmap.get(ln)
                && loop_entry.slot() < entry.slot()
            {
                nmap.push(loop_entry);
                ln += 1;
            }
            if loopmap.get(ln).is_some_and(|e| e.slot() == entry.slot()) {
                ln += 1;
            }
        }
        nmap.push(entry.with_value(IrRef(state.sub(entry.value().0))));
        index += 1;
    }
    nmap.extend_from_slice(&loopmap[ln..]);
    let highest = value_entries(&nmap)
        .map(|e| e.slot() + 1)
        .max()
        .unwrap_or(0);
    let top = u16::try_from(highest)
        .unwrap_or(u16::MAX)
        .max(osnap.topslot);
    buf.snapshot(osnap.pc, top, osnap.depth, osnap.flags, &nmap)?;
    Ok(())
}

/// The value entries of a snapshot map that restore value-stack slots (frame markers and
/// their data words skipped; a generator marker's image entries are not stack slots).
fn value_entries(map: &[SnapEntry]) -> impl Iterator<Item = SnapEntry> + '_ {
    let mut index = 0;
    core::iter::from_fn(move || {
        while let Some(&entry) = map.get(index) {
            if entry.is_gen() {
                return None;
            }
            if entry.is_frame() {
                index += 2;
                continue;
            }
            index += 1;
            return Some(entry);
        }
        None
    })
}

/// Every ref a snapshot map uses: value entries, image entries and generator objects.
fn snapshot_refs(map: &[SnapEntry]) -> impl Iterator<Item = IrRef> + '_ {
    let mut index = 0;
    core::iter::from_fn(move || {
        while let Some(&entry) = map.get(index) {
            if entry.is_frame() {
                index += 2;
                if entry.is_gen() {
                    return Some(entry.value());
                }
                continue;
            }
            index += 1;
            return Some(entry.value());
        }
        None
    })
}

/// Emits or eliminates the collected `PHI`s (LuaJIT `loop_emit_phi`).
fn emit_phis(
    buf: &mut IrBuf,
    state: &mut Unroll,
    onsnap: usize,
    loopmap: &[SnapEntry],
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
            let chain = if ir.op().is_call() {
                ir.op1
            } else if matches!(ir.op(), IrOp::ABAR | IrOp::DPROBE) {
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
        for n in onsnap..buf.snaps().len() {
            let refs: Vec<IrRef> = snapshot_refs(buf.snap_entries(n as u32)).collect();
            for r in refs {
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
