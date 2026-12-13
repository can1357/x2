//! Recording moves, constants, checked locals, truth tests and branches
//! (`docs/contracts/jit-ir.md` §3.5 "moves/constants", "checked locals", "branches", `NOT`,
//! `BOOL`).
//!
//! Moves and constants only rename slots. A branch's operands are read in `before`; `after`
//! sees which way the interpreter went and guards that direction, so the other one is the
//! guard's exit (the interpreter re-executes the branch there). Truth tests are inline for
//! `int` (`!= 0`), `float` (`!= 0.0`), the constants `True`/`False`/`None`, exact big ints and
//! functions (always true), exact `list`/`tuple`/`dict`/`str`/`bytes`/`bytearray` (their length) and objects whose
//! type has neither `__bool__` nor `__len__` (always true, under the type's version); every
//! other kind goes through `CALLG`.
//! `BR_CMP_*` guards numeric comparisons and identity; membership that
//! needs no Python is the `contains` helper guarded to its recorded outcome; other kinds go
//! through `CALLG`. Forward `JMP`s need nothing; the back edge is where the
//! recorder closes the loop.

use abi::{BranchSense, CmpFlags, CmpOp, Kind, Op, Value};
use objects::compare::RichOp;
use objects::{BuiltinType, Gc, Type, mro};

use crate::helpers::ir_ok;
use crate::ir::field::Field;
use crate::ir::ops::conv_mode;
use crate::ir::{IrBuf, IrOp, IrRef, IrType};
use crate::record::arith::{
    IdentityEquality, big_numbers, compare_guard, guard_identity_equality, identity, numeric, unify,
};
use crate::record::{
    Abort, Insn, Mode, Pending, RecResult, Recorder, Scratch, access, calls, generic, is_kpri,
};

/// The truth test of slot `slot` of the current frame, or `None` when it needs a call
/// (`__bool__`, `__len__`).
fn truth(rec: &mut Recorder, slot: usize) -> RecResult<Option<Scratch>> {
    let value = rec.value(slot);
    if let Some(len) = calls::native_len(access::runtime(rec), value)
        && calls::may_call_slot(rec, len, 0)
    {
        // A native container (`collections.deque`): its length through the trace body.
        let len = calls::emit_native_len(rec, slot, len)?;
        return Ok(Some(Scratch {
            x: len,
            y: rec.kint(0)?,
            mode: Mode::Test,
        }));
    }
    if rec.holds_wide(slot) {
        // Its representation may cross the immediate boundary without changing truth.
        return Ok(Some(Scratch {
            x: rec.get_val(slot)?,
            y: rec.ki64(0)?,
            mode: Mode::Test,
        }));
    }
    if value.kind() == Kind::Obj {
        if let Some(ty) = objects::bytes::exact_type(access::runtime(rec), value)
            && let Some(source) = access::heap_ref(rec, slot)?
        {
            access::guard_type_is(rec, source, access::runtime(rec).ty(ty))?;
            return Ok(Some(Scratch {
                x: access::bytes_len(rec, source, ty)?,
                y: rec.ki64(0)?,
                mode: Mode::Test,
            }));
        }
        return plain_object_truth(rec, slot, value);
    }
    if value.kind() == Kind::Special {
        return Ok(None);
    }
    let r = rec.get(slot)?;
    let none = IrRef::NONE_OPERAND;
    let known = |b| Scratch {
        x: none,
        y: none,
        mode: Mode::Known(b),
    };
    let test = |x, y| Scratch {
        x,
        y,
        mode: Mode::Test,
    };
    let length = |rec: &mut Recorder, field: Field| -> RecResult<Scratch> {
        let len = rec.emit(IrOp::FLOAD, IrType::I64, r.0, field as u16)?;
        Ok(test(len, rec.ki64(0)?))
    };
    Ok(Some(match rec.ty(r) {
        IrType::TRUE => known(true),
        IrType::FALSE | IrType::NONE => known(false),
        IrType::BIGINT | IrType::FUNC => known(true),
        IrType::INT => test(r, rec.kint(0)?),
        IrType::FLT => test(r, rec.kflt(0.0)?),
        IrType::BOOL if let Some(operand) = nonzero_operand(rec, r)? => {
            // The bool is `operand != 0` (a compact bool list's item): its truth is tested on
            // the operand, and the comparison dies where only this branch read it (the
            // branch's exit resumes past it).
            operand
        }
        IrType::BOOL => {
            let int = rec.emit(
                IrOp::CONV,
                IrType::INT,
                r.0,
                conv_mode(IrType::BOOL, IrType::INT),
            )?;
            test(int, rec.kint(0)?)
        }
        IrType::LIST => length(rec, Field::ListLen)?,
        IrType::TUPLE => length(rec, Field::TupleLen)?,
        IrType::DICT => {
            let dict = Gc::<objects::dict::Dict>::exact(value).ok_or(Abort("dict truth"))?;
            let len = access::dict_len(rec, r, dict)?;
            test(len, rec.ki64(0)?)
        }
        IrType::STR => {
            if let Some(text) = super::join::known_text(rec, r) {
                // Immutable contents: the outcome is a constant.
                known(objects::string::len(text) != 0)
            } else {
                // A str's code-point count is a field; a `NEWSTR` reads it from its template.
                let text = super::join::contents(rec, r);
                let len = rec.emit(IrOp::FLOAD, IrType::I64, text.0, Field::StrLength as u16)?;
                test(len, rec.ki64(0)?)
            }
        }
        _ => return Ok(None),
    }))
}

/// The truth test of the bool `r` when it is `CMPNE x 0` of an int `x`: a test of `x` against
/// zero, or of the byte `x` converts (`CONV u8.int`, a compact bool list's item) against a zero
/// byte, which the backends compare directly.
fn nonzero_operand(rec: &mut Recorder, r: IrRef) -> RecResult<Option<Scratch>> {
    if r.is_const() || rec.ir().op(r) != IrOp::CMPNE {
        return Ok(None);
    }
    let compare = rec.ir().ins(r);
    let (x, zero) = (compare.ref1(), compare.ref2());
    if rec.ty(x) != IrType::INT || zero != rec.kint(0)? {
        return Ok(None);
    }
    let test = |x, y| Scratch { x, y, mode: Mode::Test };
    if !x.is_const()
        && rec.ir().op(x) == IrOp::CONV
        && rec.ir().ins(x).op2 == conv_mode(IrType::U8, IrType::INT)
    {
        let byte = rec.ir().ins(x).ref1();
        let zero = ir_ok(rec.ir().k32(IrType::U8, 0))?;
        return Ok(Some(test(byte, zero)));
    }
    Ok(Some(test(x, zero)))
}

/// The truth test of the heap object `value` in slot `slot`: always true when its type has
/// neither `__bool__` nor `__len__` (`objects::number::truthy`'s last case), which the type's
/// version guards (defining either one on the class or a base assigns a new version, and
/// `__class__` assignment changes the type the guard loads); `None` when a slot exists.
fn plain_object_truth(rec: &mut Recorder, slot: usize, value: Value) -> RecResult<Option<Scratch>> {
    let ty = access::runtime(rec).type_of(value);
    let version = ty.version.get();
    if version == 0
        || ty.slot(objects::Slot::Bool).is_some()
        || ty.slot(objects::Slot::Len).is_some()
    {
        return Ok(None);
    }
    let r = rec.get(slot)?;
    if rec.ty(r) != IrType::OBJ {
        return Ok(None);
    }
    access::guard_type_version(rec, r, version)?;
    Ok(Some(Scratch {
        x: IrRef::NONE_OPERAND,
        y: IrRef::NONE_OPERAND,
        mode: Mode::Known(true),
    }))
}

/// The truth of slot `slot` of the current frame (a `filter` predicate's result, an `all` or
/// `any` item) as it is now, guarded ([`truth`]); a value whose truth needs a call
/// (`__bool__`, `__len__`) ends the recording.
pub(super) fn guard_result_truth(rec: &mut Recorder, slot: usize) -> RecResult<bool> {
    let value = rec.value(slot);
    let scratch = truth(rec, slot)?.ok_or(Abort("call into Python: truth of a filter result"))?;
    // Only kinds whose truth runs no Python come here.
    let rt = access::runtime_mut(rec);
    let truthy = objects::number::truthy(rt, value).map_err(|_| {
        rt.clear_exception();
        Abort("truth of a filter result")
    })?;
    rec.scratch = scratch;
    guard_truth(rec, truthy)?;
    Ok(truthy)
}

/// Guards that the operand prepared by [`truth`] has truth `truthy`.
fn guard_truth(rec: &mut Recorder, truthy: bool) -> RecResult<()> {
    let Scratch { x, y, mode } = rec.scratch;
    match mode {
        Mode::Known(known) if known == truthy => Ok(()),
        Mode::Known(_) => Err(Abort("branch outcome mismatch")),
        Mode::Test => rec.guard(if truthy { IrOp::NE } else { IrOp::EQ }, x, y),
        _ => Err(Abort("truth test without an operand")),
    }
}

/// `EXC_ENTER A, D`: the `exc_swap` helper installs `R[D]` as the top handled exception and
/// returns the previous one to A.
pub(super) fn exc_enter(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let exception = rec.get_val(insn.d as usize)?;
    let exception = rec.boxed(exception)?;
    let previous = crate::helpers::call(rec, crate::helpers::EXC_SWAP, &[exception])?;
    rec.set(insn.a, previous);
    Ok(())
}

/// `EXC_LEAVE A`: the `exc_set` helper restores `R[A]` as the top handled exception.
pub(super) fn exc_leave(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let previous = rec.get_val(insn.a)?;
    let previous = rec.boxed(previous)?;
    crate::helpers::call(rec, crate::helpers::EXC_SET, &[previous])?;
    Ok(())
}

/// `EXC_MATCH A, B, C` of an elided raise's exception (jit.md §11): its type and that type's
/// MRO are fixed by the raise's own guards (the raised class's identity and version:
/// `Recorder::guard_raised_class`, or `calls::construct_natively` before the construction
/// the raise drops), so only the class's identity is guarded; A the constant outcome. A
/// tuple or a class that is no `BaseException` ends the recording.
pub(super) fn exc_match_elided(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let target = rec.value(insn.c);
    let rt = access::runtime(rec);
    let class = Gc::<Type>::downcast(target)
        .filter(|class| mro::is_subtype(*class, rt.ty(BuiltinType::BaseException)))
        .ok_or(Abort("elided exception matched against a tuple"))?;
    let ty = rt.type_of(rec.value(insn.b));
    let class_ref = rec.get_val(insn.c)?;
    crate::record::calls::guard_identity(rec, class_ref, target)?;
    rec.set(insn.a, IrBuf::kbool(mro::is_subtype(ty, class)));
    Ok(())
}

/// `EXC_MATCH A, B, C` of an exception against one class (no tuple): the version of the
/// exception's type (which fixes the type and its MRO: assigning `__bases__` changes it) and
/// the class's identity guarded, A the constant outcome (`isinstance` of the recorded type);
/// a tuple, a class that is no `BaseException` (the interpreter's `TypeError`), an
/// unversioned type or a non-object exception through `CALLG`.
pub(super) fn exc_match(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let target = rec.value(insn.c);
    let rt = access::runtime(rec);
    let Some(class) = Gc::<Type>::downcast(target) else {
        return generic::callg(rec, insn);
    };
    if !mro::is_subtype(class, rt.ty(BuiltinType::BaseException)) {
        return generic::callg(rec, insn);
    }
    let ty = rt.type_of(rec.value(insn.b));
    let version = ty.version.get();
    if version == 0 {
        return generic::callg(rec, insn);
    }
    let Some(exception) = access::heap_ref(rec, insn.b)? else {
        return generic::callg(rec, insn);
    };
    access::guard_type_version(rec, exception, version)?;
    let class_ref = rec.get_val(insn.c)?;
    crate::record::calls::guard_identity(rec, class_ref, target)?;
    rec.set(insn.a, IrBuf::kbool(mro::is_subtype(ty, class)));
    Ok(())
}

/// Takes the snapshot of a branch's outcome guard at the successor not taken (LuaJIT's branch
/// exits): the test has no effect, so an exit goes on there instead of evaluating it again.
fn branch_snapshot(rec: &mut Recorder, insn: &Insn, taken: bool) -> RecResult<()> {
    let other = if taken { insn.next } else { insn.target() };
    rec.take_snapshot(other, crate::ir::snap::SNAP_BRANCH)?;
    rec.needsnap = false;
    Ok(())
}

/// A branch whose arms only set one slot, from a constant, another slot, or an immediate-int
/// constant addition/subtraction, in the rooted frame: `BR_*; SET dst; JMP join; SET dst; join:`
/// (`x = a if test else b`) or `BR_* -> join; SET dst; join:` (`if test: x = a`), each `SET` a
/// `LOAD_CONST`, `LOAD_SMALLINT`, `MOVE`, `ADDVK` or `SUBVK`. Keep the outcome guard until the
/// interpreter actually reaches the join: a trace can end at an anchor in an arm and must still
/// represent just that path. At the join the guard becomes the condition of a `SELECT` of the
/// two values, so the other arm no longer exits.
pub(super) struct Diamond {
    guard: IrRef,
    /// The branch bytecode PC (used as the snapshot PC when an arm emits a guard).
    branch_pc: u32,
    /// `rec.slots[baseslot + slot]` right before the branch.
    prev_slot: IrRef,
    /// Optional source slot loaded by the taken arm and its pre-branch ref.
    prev_src: Option<(usize, IrRef)>,
    /// The IR length right after the taken arm (starts at `guard + 1`).
    arm_end: IrRef,
    /// The guard's compare: it holds on the arm the interpreter took.
    test: (IrOp, IrRef, IrRef),
    slot: usize,
    taken: Arm,
    other: Arm,
    expected: u32,
    /// The arm's `JMP` (`u32::MAX` for the one-armed shape).
    jump: u32,
    join: u32,
}

/// The value an arm of a [`Diamond`] leaves in its slot.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Arm {
    Const(u32),
    Small(i64),
    /// A slot's ref at the branch (loaded, or `None` for an unloaded slot whose runtime
    /// value at the branch has type `IrType`).
    Value(usize, Option<IrRef>, IrType),
    /// An immediate-int slot plus a constant immediate-int delta (`ADDVK` / `SUBVK`).
    AddK(usize, Option<IrRef>, i64),
}

impl Arm {
    /// The arm `insn` sets its slot with.
    fn of(rec: &Recorder, insn: &Insn) -> Option<Self> {
        match insn.op {
            Op::LOAD_CONST => Some(Self::Const(insn.d)),
            Op::LOAD_SMALLINT => Some(Self::Small(insn.sd)),
            Op::MOVE => {
                let src = insn.d as usize;
                if let Some(r) = rec.peek(src) {
                    Some(Self::Value(src, Some(r), rec.ty(r).base()))
                } else {
                    let t = super::value_type(rec.value(src));
                    (!matches!(t, IrType::VAL | IrType::I64 | IrType::NIL) && !is_kpri(t))
                        .then_some(Self::Value(src, None, t))
                }
            }
            Op::ADDVK | Op::SUBVK => {
                let src = insn.b;
                let peek = rec.peek(src);
                if let Some(r) = peek {
                    if rec.ty(r).base() != IrType::INT {
                        return None;
                    }
                } else if !rec.value(src).is_int() {
                    return None;
                }
                let c = *rec.code().consts().get(insn.c)?;
                let k = c.is_int().then(|| c.as_int())?;
                let delta = if insn.op == Op::SUBVK { k.checked_neg()? } else { k };
                (Value::INT_MIN..=Value::INT_MAX)
                    .contains(&delta)
                    .then_some(Self::AddK(src, peek, delta))
            }
            _ => None,
        }
    }

    /// The IR type the arm's value has: one a `SELECT` merges, not a wide int or a
    /// primitive constant's own type.
    fn ty(self, rec: &Recorder) -> Option<IrType> {
        let t = match self {
            Self::Const(k) => super::value_type(*rec.code().consts().get(k as usize)?),
            Self::Small(_) | Self::AddK(_, _, _) => IrType::INT,
            Self::Value(_, _, t) => t,
        };
        (!matches!(t, IrType::I64 | IrType::NIL) && !is_kpri(t)).then_some(t)
    }

    /// True when loading this arm may emit a guard (`SLOAD` or `ADDOV`).
    const fn guarded(self) -> bool {
        matches!(self, Self::AddK(_, _, _) | Self::Value(_, None, _))
    }

    /// The source frame slot this arm reads, if it was unloaded before the branch.
    const fn unloaded_src(self) -> Option<usize> {
        match self {
            Self::Value(src, None, _) | Self::AddK(src, None, _) => Some(src),
            _ => None,
        }
    }

    /// The value as [`Op::LOAD_CONST`], [`Op::LOAD_SMALLINT`], [`Op::MOVE`] or
    /// [`Op::ADDVK`]/[`Op::SUBVK`] records it.
    fn load(self, rec: &mut Recorder) -> RecResult<IrRef> {
        match self {
            Self::Const(k) => {
                let value = rec.code().consts().get(k as usize).copied();
                rec.constant(value.ok_or(Abort("constant out of range"))?)
            }
            Self::Small(n) => rec.kint(n),
            Self::Value(_, Some(r), _) => Ok(r),
            Self::Value(src, None, _) => rec.get(src),
            Self::AddK(src, r, delta) => {
                let base = match r {
                    Some(r) => r,
                    None => rec.get(src)?,
                };
                if rec.ty(base).base() != IrType::INT {
                    return Err(Abort("diamond addk non-int"));
                }
                let k = rec.kint(delta)?;
                rec.emit(IrOp::ADDOV, IrType::INT.guarded(), base.0, k.0)
            }
        }
    }
}

impl Diamond {
    fn recognize(rec: &Recorder, insn: &Insn, next: u32, guard: IrRef) -> Option<Self> {
        // Only the rooted loop frame, and a guard on two integers: user truth and untaken
        // expressions never run.
        if !rec.frames.is_empty()
            || rec.elided.is_some()
            || insn.target() <= insn.next
            || rec.ir.nins().0.checked_sub(1) != Some(guard.0)
            || !rec.ir.ins(guard).t.is_guard()
        {
            return None;
        }
        let ins = rec.ir.ins(guard);
        let (x, y) = (ins.ref1(), ins.ref2());
        if !matches!(ins.op(), IrOp::EQ | IrOp::NE | IrOp::LT | IrOp::LE | IrOp::GT | IrOp::GE)
            || !matches!(rec.ty(x).base(), IrType::INT | IrType::I64)
            || rec.ty(x).base() != rec.ty(y).base()
            || (x.is_const() && y.is_const())
        {
            return None;
        }
        let code = rec.code();
        let left = super::decode(code, insn.next)?;
        let fall = Arm::of(rec, &left)?;
        let (target, jump, join) = if left.next == insn.target() {
            // One-armed: the branch skips the arm, leaving the slot as it was.
            let prev = rec.peek(left.a)?;
            (Arm::Value(left.a, Some(prev), rec.ty(prev).base()), u32::MAX, insn.target())
        } else {
            let right = super::decode(code, insn.target())?;
            let jump = super::decode(code, left.next)?;
            if left.a != right.a || jump.op != Op::JMP || jump.next != right.pc || jump.target() != right.next {
                return None;
            }
            (Arm::of(rec, &right)?, jump.pc, right.next)
        };
        if fall.ty(rec)? != target.ty(rec)? {
            return None;
        }
        let prev_slot = rec.peek(left.a).unwrap_or(IrRef::NONE_OPERAND);
        let (taken, other) = if next == insn.target() { (target, fall) } else { (fall, target) };
        let prev_src = taken
            .unloaded_src()
            .map(|src| (src, rec.peek(src).unwrap_or(IrRef::NONE_OPERAND)));
        Some(Self {
            guard,
            branch_pc: insn.pc,
            prev_slot,
            prev_src,
            arm_end: IrRef(guard.0 + 1),
            test: (ins.op(), x, y),
            slot: left.a,
            taken,
            other,
            expected: next,
            jump,
            join,
        })
    }

    /// Records the guard's diamond, if `insn` heads one: at once when the interpreter
    /// jumped straight to the join, else once its arm gets there ([`Self::advance`]).
    fn start(rec: &mut Recorder, insn: &Insn, next: u32, guard: IrRef) -> RecResult<()> {
        match Self::recognize(rec, insn, next, guard) {
            Some(diamond) if next == diamond.join => diamond.select(rec),
            diamond => {
                rec.diamond = diamond;
                Ok(())
            }
        }
    }

    pub(super) fn advance(mut self, rec: &mut Recorder, insn: &Insn, next: u32) -> RecResult<()> {
        if insn.pc != self.expected || rec.generic {
            return Ok(());
        }
        let pure_set = matches!(insn.op, Op::LOAD_CONST | Op::LOAD_SMALLINT | Op::MOVE);
        let addk_set = matches!(insn.op, Op::ADDVK | Op::SUBVK)
            && matches!(self.taken, Arm::AddK(_, _, _))
            && rec.value(self.slot).is_int();
        if insn.op == Op::JMP {
            let ok = if matches!(self.taken, Arm::AddK(_, _, _)) {
                // `arith::after` for the first-arm `ADDVK`/`SUBVK` ran after our previous step.
                (self.arm_end.0..rec.ir.nins().0)
                    .map(IrRef)
                    .all(|r| matches!(rec.ir.op(r), IrOp::ADDOV | IrOp::SUBOV | IrOp::ADD | IrOp::SUB))
            } else {
                rec.ir.nins() == self.arm_end
            };
            if !ok {
                return Ok(());
            }
        } else if pure_set && !self.taken.guarded() {
            if rec.ir.nins() != self.arm_end {
                return Ok(());
            }
        } else if pure_set && self.taken.guarded() {
            // `MOVE` from an unloaded slot emits only `SLOAD` (and possibly `UNBOX`).
            let ok = (self.arm_end.0..rec.ir.nins().0)
                .map(IrRef)
                .all(|r| matches!(rec.ir.op(r), IrOp::SLOAD | IrOp::UNBOX));
            if !ok {
                return Ok(());
            }
            self.arm_end = rec.ir.nins();
        } else if addk_set {
            // Immediate-int `ADDVK`/`SUBVK` emits only slot load/unbox and integer arithmetic.
            let ok = (self.arm_end.0..rec.ir.nins().0).map(IrRef).all(|r| {
                matches!(
                    rec.ir.op(r),
                    IrOp::SLOAD | IrOp::UNBOX | IrOp::ADDOV | IrOp::SUBOV | IrOp::ADD | IrOp::SUB
                )
            });
            if !ok {
                return Ok(());
            }
            self.arm_end = rec.ir.nins();
        } else {
            return Ok(());
        }
        let set = pure_set || addk_set;
        if next == self.jump && set {
            self.expected = next;
            rec.diamond = Some(self);
            return Ok(());
        }
        if next != self.join || !(set || insn.op == Op::JMP) {
            return Ok(());
        }
        self.select(rec)
    }

    /// Replaces the outcome guard with a `SELECT` of the arms' values into the slot.
    fn select(self, rec: &mut Recorder) -> RecResult<()> {
        // Drop the outcome guard, its snapshot and any loads/arithmetic the taken arm emitted,
        // keeping the type guard(s) that proved the condition. `finish_insn` runs `advance`
        // before `Pending::Arith`, so clear any pending completion from the taken `ADDVK`/`SUBVK`.
        rec.ir.rollback(self.guard);
        rec.pending = Pending::Done;
        let guarded = self.taken.guarded() || self.other.guarded();
        if guarded {
            // Restore the pre-branch slot state so any `SLOAD`/`ADDOV` guard exits cleanly to
            // the branch instruction rather than an arm's `SNAP_BRANCH` successor.
            if let Some(slot) = rec.slots.get_mut(rec.baseslot + self.slot) {
                *slot = self.prev_slot;
            }
            if let Some((src, prev)) = self.prev_src
                && let Some(slot) = rec.slots.get_mut(rec.baseslot + src)
            {
                *slot = prev;
            }
            rec.take_snapshot(self.branch_pc, 0)?;
            rec.needsnap = false;
        }
        if self.taken == self.other {
            if guarded {
                let value = self.taken.load(rec)?;
                rec.set(self.slot, value);
                rec.needsnap = true;
            }
            return Ok(());
        }
        let (op, x, y) = self.test;
        let (cmp, x, y) = match op {
            IrOp::EQ => (IrOp::CMPEQ, x, y),
            IrOp::NE => (IrOp::CMPNE, x, y),
            IrOp::LT => (IrOp::CMPLT, x, y),
            IrOp::LE => (IrOp::CMPLE, x, y),
            IrOp::GT => (IrOp::CMPLT, y, x),
            _ => (IrOp::CMPLE, y, x),
        };
        let cond = rec.emit(cmp, IrType::BOOL, x.0, y.0)?;
        let taken = self.taken.load(rec)?;
        let other = self.other.load(rec)?;
        let pair = rec.emit(IrOp::CARG, IrType::NIL, taken.0, other.0)?;
        let value = rec.emit(IrOp::SELECT, rec.ty(taken).base(), cond.0, pair.0)?;
        rec.set(self.slot, value);
        if guarded {
            rec.needsnap = true;
        }
        Ok(())
    }
}

/// Records a move, constant, checked local or branch before it runs.
pub(super) fn before(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    match insn.op {
        Op::MOVE => {
            let r = rec.get_val(insn.d as usize)?;
            rec.set(insn.a, r);
        }
        Op::CLEAR => {
            let unbound = rec.kval(Value::UNBOUND)?;
            for slot in insn.a..insn.a + insn.d as usize {
                rec.set(slot, unbound);
            }
        }
        Op::LOAD_CONST => {
            let value = rec
                .code()
                .consts()
                .get(insn.d as usize)
                .copied()
                .ok_or(Abort("constant out of range"))?;
            let k = rec.constant(value)?;
            rec.set(insn.a, k);
        }
        Op::LOAD_SMALLINT => {
            let k = rec.kint(insn.sd)?;
            rec.set(insn.a, k);
        }
        Op::LOAD_NONE => rec.set(insn.a, IrRef::NONE),
        Op::LOAD_BOOL => rec.set(insn.a, IrBuf::kbool(insn.d != 0)),
        Op::COPY_RANGE => {
            let count = insn.c;
            let mut refs = Vec::with_capacity(count);
            for slot in insn.b..insn.b + count {
                refs.push(rec.get_val(slot)?);
            }
            for (offset, r) in refs.into_iter().enumerate() {
                rec.set(insn.a + offset, r);
            }
        }
        Op::LOAD_LOCAL => {
            let r = bound(rec, insn.d as usize)?;
            rec.set(insn.a, r);
        }
        Op::DELETE_LOCAL => {
            bound(rec, insn.a)?;
            let unbound = rec.kval(Value::UNBOUND)?;
            rec.set(insn.a, unbound);
        }
        Op::JMP => {}
        Op::LOAD_COMMON_CONST => rec.pending = Pending::Control,
        Op::BR_TRUE | Op::BR_FALSE | Op::NOT | Op::BOOL => {
            let slot = if matches!(insn.op, Op::BR_TRUE | Op::BR_FALSE) {
                insn.a
            } else {
                insn.d as usize
            };
            let Some(prepared) = truth(rec, slot)? else {
                return generic::callg(rec, insn);
            };
            rec.scratch = prepared;
            rec.pending = Pending::Control;
        }
        Op::BR_CMP_VV | Op::BR_CMP_VK => return compare_branch(rec, insn),
        _ => return generic::callg(rec, insn),
    }
    Ok(())
}

/// The value of slot `slot`, guarded bound when the trace does not know its type.
fn bound(rec: &mut Recorder, slot: usize) -> RecResult<IrRef> {
    let r = rec.get_val(slot)?;
    if rec.ty(r) == IrType::VAL && !r.is_const() {
        let unbound = rec.kval(Value::UNBOUND)?;
        rec.guard(IrOp::NE, r, unbound)?;
    }
    Ok(r)
}

/// `BR_CMP_VV`/`BR_CMP_VK`: prepares the operands of the comparison.
fn compare_branch(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if let Some(scratch) = super::case_eq::fused_compare(rec, insn)? {
        rec.scratch = scratch;
        rec.pending = Pending::Control;
        return Ok(());
    }
    let Some(flags) = CmpFlags::from_u8(insn.c as u8) else {
        return Err(Abort("bad comparison flags"));
    };
    let constant = (insn.op == Op::BR_CMP_VK)
        .then(|| rec.code().consts().get(insn.b).copied())
        .flatten();
    let vx = rec.value(insn.a);
    let vy = constant.unwrap_or_else(|| rec.value(insn.b));
    let op = flags.op();
    if let Some(rich) = RichOp::from_cmp(op)
        && let Some(settled) = guard_identity_equality(rec, rich, insn.a, insn.b, constant)?
    {
        if let IdentityEquality::Compare(scratch) = settled {
            rec.scratch = scratch;
            rec.pending = Pending::Control;
        }
        return Ok(());
    }
    let second = |rec: &mut Recorder, typed: bool| match constant {
        Some(value) => rec.constant(value),
        None if typed => rec.get(insn.b),
        None => rec.get_val(insn.b),
    };
    let scratch = match op {
        CmpOp::Is | CmpOp::IsNot => {
            let x = rec.get_val(insn.a)?;
            let y = second(rec, false)?;
            identity(rec, x, y, op == CmpOp::IsNot)?
        }
        CmpOp::In | CmpOp::NotIn => {
            let (item, container) = flags.operands(vx, vy);
            let Some(found) = access::membership_outcome(rec, item, container) else {
                return generic::callg(rec, insn);
            };
            // Decided before the instruction runs: the outcome guard fixes the branch
            // direction (nothing left for `after`).
            let x = if flags.constant_left() && vx.is_heap() {
                rec.get(insn.a)?
            } else {
                rec.get_val(insn.a)?
            };
            let y = second(rec, !flags.constant_left() && vy.is_heap())?;
            let (item, container) = flags.operands((x, vx), (y, vy));
            return access::membership(rec, item, container, found);
        }
        CmpOp::Eq | CmpOp::Ne | CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge
            if let Some(scratch) =
                super::arith::inline_compare(rec, flags.operands((None, insn.a), (constant, insn.b)))? =>
        {
            scratch
        }
        _ if op != CmpOp::Is && op != CmpOp::IsNot && big_numbers(rec, vx, vy) => {
            // A big int against a number: the `num_compare` helper's bool, guarded to the
            // outcome like an identity.
            let rich = match op {
                CmpOp::Eq => RichOp::Eq,
                CmpOp::Ne => RichOp::Ne,
                CmpOp::Lt => RichOp::Lt,
                CmpOp::Le => RichOp::Le,
                CmpOp::Gt => RichOp::Gt,
                CmpOp::Ge => RichOp::Ge,
                _ => return generic::callg(rec, insn),
            };
            let x = rec.get_val(insn.a)?;
            let y = second(rec, false)?;
            let (x, y) = flags.operands(x, y);
            let holds = access::num_compare(rec, x, y, rich)?;
            Scratch {
                x: holds,
                y: rec.kval(Value::TRUE)?,
                mode: Mode::Identity,
            }
        }
        _ if op.is_ordering() && numeric(vx) && numeric(vy) => {
            let x = rec.get(insn.a)?;
            let y = second(rec, true)?;
            let (x, y) = flags.operands(x, y);
            let (x, y, flt) = unify(rec, x, y)?;
            Scratch {
                x,
                y,
                mode: Mode::Numeric { flt },
            }
        }
        CmpOp::Eq | CmpOp::Ne
            if objects::bytes::exact_type(access::runtime(rec), vx).is_some()
                && objects::bytes::exact_type(access::runtime(rec), vy).is_some() =>
        {
            let a = access::value_ref(rec, insn.a)?;
            let b = second(rec, false)?;
            Scratch {
                x: access::bytes_equal(rec, a, b)?,
                y: rec.kval(Value::from_bool(op == CmpOp::Eq))?,
                mode: Mode::Identity,
            }
        }
        CmpOp::Eq | CmpOp::Ne if vx.is_str() && vy.is_str() => {
            let x = rec.get(insn.a)?;
            let y = second(rec, true)?;
            let [x, y] = access::str_equal(rec, (x, vx), (y, vy))?;
            Scratch { x, y, mode: if op == CmpOp::Eq { Mode::Identity } else { Mode::Distinct } }
        }
        CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge if vx.is_str() && vy.is_str() => {
            let x = rec.get(insn.a)?;
            let y = second(rec, true)?;
            let (x, y) = flags.operands((x, vx), (y, vy));
            super::str_order::compare(rec, x, y, None)?
        }
        _ => match native_comparison(rec, insn, flags, constant)? {
            Some(scratch) => scratch,
            None => return generic::callg(rec, insn),
        },
    };
    rec.scratch = scratch;
    rec.pending = Pending::Control;
    Ok(())
}

/// The outcome of a `BR_CMP_*` rich comparison with an instance operand whose first protocol
/// step is a native special method with a direct body (`calls::native_operator_call`): the
/// body called, a `NotImplemented` result leaving before the instruction, and the result
/// guarded to be a `bool` (another result leaves before the instruction too, the interpreter
/// calling the body again, so only a body without writes or callbacks qualifies), tested for
/// truth. `None` (nothing emitted) when the comparison does not qualify.
fn native_comparison(
    rec: &mut Recorder,
    insn: &Insn,
    flags: CmpFlags,
    constant: Option<Value>,
) -> RecResult<Option<Scratch>> {
    let Some(rich) = RichOp::from_cmp(flags.op()) else { return Ok(None) };
    let vx = rec.value(insn.a);
    let vy = constant.unwrap_or_else(|| rec.value(insn.b));
    if vx.kind() != Kind::Obj && vy.kind() != Kind::Obj {
        return Ok(None);
    }
    let x = calls::OperandRef { value: vx, r: rec.get(insn.a)? };
    let y = calls::OperandRef {
        value: vy,
        r: match constant {
            Some(value) => rec.constant(value)?,
            None => rec.get(insn.b)?,
        },
    };
    let (left, right) = flags.operands(x, y);
    let operator = vm::dunder::Operator::Compare(rich);
    let Some(result) = calls::native_operator_call(rec, left, right, operator, true)? else {
        return Ok(None);
    };
    let result = if rec.ty(result).base() == IrType::BOOL {
        result
    } else {
        // Another result's truth may run Python: the interpreter takes the instruction.
        let boxed = rec.boxed(result)?;
        rec.take_snapshot(rec.pc, crate::ir::snap::SNAP_DECLINED)?;
        rec.needsnap = false;
        let unboxed = rec.emit(IrOp::UNBOX, IrType::BOOL.guarded(), boxed.0, 0)?;
        rec.needsnap = true;
        unboxed
    };
    let int = rec.emit(IrOp::CONV, IrType::INT, result.0, conv_mode(IrType::BOOL, IrType::INT))?;
    Ok(Some(Scratch { x: int, y: rec.kint(0)?, mode: Mode::Test }))
}

/// Records the observed outcome: the branch direction or the written result.
pub(super) fn after(rec: &mut Recorder, insn: &Insn, next: u32) -> RecResult<()> {
    match insn.op {
        Op::LOAD_COMMON_CONST => {
            let k = rec.kobj(rec.value(insn.a))?;
            rec.set(insn.a, k);
            Ok(())
        }
        Op::BR_TRUE | Op::BR_FALSE => {
            let taken = next == insn.target();
            if matches!(rec.scratch.mode, Mode::Test) {
                branch_snapshot(rec, insn, taken)?;
                let guard = rec.ir.nins();
                guard_truth(rec, taken ^ (insn.op == Op::BR_FALSE))?;
                Diamond::start(rec, insn, next, guard)
            } else {
                guard_truth(rec, taken ^ (insn.op == Op::BR_FALSE))
            }
        }
        Op::NOT | Op::BOOL => {
            let result = rec.value(insn.a);
            if !result.is_bool() {
                return Err(Abort("truth test without a bool"));
            }
            let result = result.as_bool();
            guard_truth(rec, result ^ (insn.op == Op::NOT))?;
            rec.set(insn.a, IrBuf::kbool(result));
            Ok(())
        }
        Op::BR_CMP_VV | Op::BR_CMP_VK => {
            let flags = CmpFlags::from_u8(insn.c as u8).ok_or(Abort("bad comparison flags"))?;
            let taken = next == insn.target();
            let holds = taken != (flags.sense() == BranchSense::IfFalse);
            let Scratch { x, y, mode } = rec.scratch;
            let guard = match mode {
                Mode::Known(known) if known == holds => return Ok(()),
                Mode::Identity | Mode::Distinct => {
                    let distinct = flags.op() == CmpOp::IsNot || mode == Mode::Distinct;
                    if holds ^ distinct { IrOp::EQ } else { IrOp::NE }
                }
                Mode::Numeric { flt } => compare_guard(flags.op(), flt, holds),
                // A special method's `bool` result (`native_comparison`).
                Mode::Test => {
                    if holds { IrOp::NE } else { IrOp::EQ }
                }
                _ => return Err(Abort("comparison without operands")),
            };
            branch_snapshot(rec, insn, taken)?;
            let at = rec.ir.nins();
            rec.guard(guard, x, y)?;
            Diamond::start(rec, insn, next, at)
        }
        _ => Ok(()),
    }
}
