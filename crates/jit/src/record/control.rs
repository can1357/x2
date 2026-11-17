//! Recording moves, constants, checked locals, truth tests and branches
//! (`docs/contracts/jit-ir.md` §3.5 "moves/constants", "checked locals", "branches", `NOT`,
//! `BOOL`).
//!
//! Moves and constants only rename slots. A branch's operands are read in `before`; `after`
//! sees which way the interpreter went and guards that direction, so the other one is the
//! guard's exit (the interpreter re-executes the branch there). Truth tests are inline for
//! `int` (`!= 0`), `float` (`!= 0.0`), the constants `True`/`False`/`None`, exact big ints and
//! functions (always true) and exact `list`/`tuple`/`dict` (their length); every other kind
//! goes through `CALLG`. `BR_CMP_*` guards numeric comparisons and identity; membership that
//! needs no Python is the `contains` helper guarded to its recorded outcome; other kinds go
//! through `CALLG`. Forward `JMP`s need nothing; the back edge is where the
//! recorder closes the loop.

use abi::{BranchSense, CmpFlags, CmpOp, Kind, Op, Value};
use objects::compare::RichOp;
use objects::{BuiltinType, Gc, Type, mro};

use crate::ir::field::Field;
use crate::ir::ops::conv_mode;
use crate::ir::{IrBuf, IrOp, IrRef, IrType};
use crate::record::arith::{big_numbers, compare_guard, numeric, unify};
use crate::record::{Abort, Insn, Mode, Pending, RecResult, Recorder, Scratch, access, generic};

/// The truth test of slot `slot` of the current frame, or `None` when it needs Python
/// (`__bool__`, `__len__`) or a length x2 has no field for (`str`).
fn truth(rec: &mut Recorder, slot: usize) -> RecResult<Option<Scratch>> {
    let value = rec.value(slot);
    if matches!(value.kind(), Kind::Str | Kind::Obj | Kind::Special) {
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
        IrType::DICT => length(rec, Field::DictUsed)?,
        _ => return Ok(None),
    }))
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

/// `EXC_MATCH A, B, C` of an elided raise's exception (jit.md §11): its type is fixed by the
/// raise's own guards, so only the class's identity is guarded; A the constant outcome. A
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

/// `EXC_MATCH A, B, C` of an exception against one class (no tuple): the exception's exact
/// type and the class's identity guarded, A the constant outcome (`isinstance` of the
/// recorded type); a tuple, a class that is no `BaseException` (the interpreter's
/// `TypeError`) or a non-object exception through `CALLG`.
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
    let Some(exception) = access::heap_ref(rec, insn.b)? else {
        return generic::callg(rec, insn);
    };
    access::guard_type_is(rec, exception, ty)?;
    let class_ref = rec.get_val(insn.c)?;
    crate::record::calls::guard_identity(rec, class_ref, target)?;
    rec.set(insn.a, IrBuf::kbool(mro::is_subtype(ty, class)));
    Ok(())
}

/// Takes the snapshot of a branch's outcome guard at the successor not taken (LuaJIT's branch
/// exits): the test has no effect, so an exit goes on there instead of evaluating it again.
fn branch_snapshot(rec: &mut Recorder, insn: &Insn, taken: bool) -> RecResult<()> {
    let other = if taken { insn.next } else { insn.target() };
    rec.take_snapshot(other, 0)?;
    rec.needsnap = false;
    Ok(())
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
    let Some(flags) = CmpFlags::from_u8(insn.c as u8) else {
        return Err(Abort("bad comparison flags"));
    };
    let constant = (insn.op == Op::BR_CMP_VK)
        .then(|| rec.code().consts().get(insn.b).copied())
        .flatten();
    let vx = rec.value(insn.a);
    let vy = constant.unwrap_or_else(|| rec.value(insn.b));
    let op = flags.op();
    let second = |rec: &mut Recorder, typed: bool| match constant {
        Some(value) => rec.constant(value),
        None if typed => rec.get(insn.b),
        None => rec.get_val(insn.b),
    };
    let scratch = match op {
        CmpOp::Is | CmpOp::IsNot => {
            let x = rec.get_val(insn.a)?;
            let y = second(rec, false)?;
            Scratch {
                x: rec.boxed(x)?,
                y: rec.boxed(y)?,
                mode: Mode::Identity,
            }
        }
        CmpOp::In | CmpOp::NotIn => {
            let Some(found) = access::membership_outcome(rec, vx, vy) else {
                return generic::callg(rec, insn);
            };
            // Decided before the instruction runs: the helper's result is guarded to the
            // outcome, which fixes the branch direction (nothing left for `after`).
            let item = rec.get_val(insn.a)?;
            let container = second(rec, false)?;
            let item = rec.boxed(item)?;
            let container = rec.boxed(container)?;
            return access::membership(rec, item, container, found);
        }
        CmpOp::Eq | CmpOp::Ne | CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge
            if {
                let wide_y = constant.is_none() && rec.holds_wide(insn.b);
                (rec.holds_wide(insn.a) || wide_y)
                    && (vx.is_int() || rec.holds_wide(insn.a))
                    && (vy.is_int() || wide_y)
            } =>
        {
            // A wide int (`i64`) against an int: both as `i64`, the usual numeric guard.
            let x = if rec.holds_wide(insn.a) {
                rec.get_val(insn.a)?
            } else {
                rec.get(insn.a)?
            };
            let y = match constant {
                Some(value) => rec.constant(value)?,
                None if rec.holds_wide(insn.b) => rec.get_val(insn.b)?,
                None => rec.get(insn.b)?,
            };
            Scratch {
                x: access::widen(rec, x)?,
                y: access::widen(rec, y)?,
                mode: Mode::Numeric { flt: false },
            }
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
            let (x, y, flt) = unify(rec, x, y)?;
            Scratch {
                x,
                y,
                mode: Mode::Numeric { flt },
            }
        }
        CmpOp::Eq | CmpOp::Ne if vx.is_str() && vy.is_str() => {
            // `str_eq` (identity first, as interned constants compare) as a `val` bool,
            // guarded like an identity against the bool that means "the comparison holds".
            let x = rec.get(insn.a)?;
            let y = second(rec, true)?;
            let equal = access::str_equal(rec, x, y)?;
            Scratch {
                x: equal,
                y: rec.kval(Value::from_bool(op == CmpOp::Eq))?,
                mode: Mode::Identity,
            }
        }
        _ => return generic::callg(rec, insn),
    };
    rec.scratch = scratch;
    rec.pending = Pending::Control;
    Ok(())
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
            }
            guard_truth(rec, taken ^ (insn.op == Op::BR_FALSE))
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
                Mode::Identity => {
                    if holds ^ (flags.op() == CmpOp::IsNot) {
                        IrOp::EQ
                    } else {
                        IrOp::NE
                    }
                }
                Mode::Numeric { flt } => compare_guard(flags.op(), flt, holds),
                _ => return Err(Abort("comparison without operands")),
            };
            branch_snapshot(rec, insn, taken)?;
            rec.guard(guard, x, y)
        }
        _ => Ok(()),
    }
}
