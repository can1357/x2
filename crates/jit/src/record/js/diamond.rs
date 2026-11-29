//! If-conversion of small numeric diamonds (`JS_BR_CMP` on two Numbers, `JS_BR_TRUTHY`):
//! both arms are recorded as straight-line IR and their results merged with `SELECT`, instead
//! of a guard on the observed outcome whose other side exits.
//!
//! - Shapes, forward in the current frame: `BR -> T; arm1; JMP J; T: arm2; J:` and
//!   `BR -> J; arm1; J:`. An arm holds at most [`ARM_MAX`] of `MOVE`, `LOAD_SMALLINT`, a
//!   numeric `LOAD_CONST`, `JS_BINOP`/`JS_BINOP_K` `+ - * /` and comparisons on Numbers,
//!   `JS_UNARY` `+ - ++ --` of a Number, and typed-array element stores.
//! - Both arms are recorded from the pre-branch slot map, with concrete values computed for
//!   the arm that does not run, so every lowering decision (int overflow, store bounds) holds
//!   for the values of this recording. Every guard either arm emits takes the branch's own
//!   snapshot: an exit resumes at the branch with the pre-branch state, and the interpreter
//!   evaluates the test and the arm again.
//! - A slot either arm writes that is live at the join gets `SELECT(cond, a, b)` of the two
//!   arms' values (the pre-branch value for an arm that leaves it alone); both must have one
//!   IR type. A dead one is forgotten.
//! - An element store becomes load, select, store of the raw element after every guard of
//!   both arms: the untaken arm writes the element back unchanged.
//! - Anything else (another op, a non-Number operand, an index out of bounds, a snapshot,
//!   mismatched types) rolls the IR and the slot map back and the branch records as usual.
//!
//! While the interpreter runs the arm the branch took, the recorder records nothing until the
//! frame reaches the join (`Recorder::js_join`).

use abi::{CmpOp, Op, Value};
use compiler::opflags::{
    JS_BINOP_K_LEFT, JS_BR_CMP_SENSE_BIT, JS_BR_IF_TRUE, JS_OP_ADD, JS_OP_DIV, JS_OP_GE,
    JS_OP_MUL, JS_OP_SEQ, JS_OP_SUB, JS_UNARY_DEC, JS_UNARY_INC, JS_UNARY_NEG, JS_UNARY_POS,
    JS_UNARY_TONUMERIC,
};

use super::{Operand, binop_op, branch_cmp_op, cmp_op, flags, int_arithmetic, number, typed};
use crate::ir::{IrOp, IrRef, IrType};
use crate::record::{Insn, Mode, RecResult, Recorder, Scratch, arith, decode, js_local_row};

/// The most instructions an arm may hold.
const ARM_MAX: usize = 12;

/// A concrete value an arm computes, of the IR type of its ref.
#[derive(Clone, Copy)]
enum Num {
    Int(i64),
    Flt(f64),
    Bool(bool),
}

impl Num {
    fn flt(self) -> f64 {
        match self {
            Self::Int(i) => i as f64,
            Self::Flt(f) => f,
            Self::Bool(b) => f64::from(u8::from(b)),
        }
    }
}

/// The word offsets of a diamond: each arm's first and end (exclusive, its `JMP` excluded),
/// and the join.
struct Shape {
    first: (u32, u32),
    second: (u32, u32),
    join: u32,
}

/// One recorded arm: the slots it wrote (in order, each once, with its last value) and its
/// prepared element stores.
#[derive(Default)]
struct Arm {
    writes: Vec<(usize, IrRef, Num)>,
    stores: Vec<typed::ArmStore>,
}

impl Arm {
    fn write(&mut self, slot: usize, r: IrRef, n: Num) {
        match self.writes.iter_mut().find(|w| w.0 == slot) {
            Some(w) => *w = (slot, r, n),
            None => self.writes.push((slot, r, n)),
        }
    }

    fn written(&self, slot: usize) -> Option<(IrRef, Num)> {
        self.writes.iter().find(|w| w.0 == slot).map(|&(_, r, n)| (r, n))
    }

    /// The Number in `slot` as this arm sees it: its own write, else the pre-branch value.
    fn read(&self, rec: &mut Recorder, slot: usize) -> RecResult<Option<(IrRef, Num)>> {
        if let Some(found) = self.written(slot) {
            return Ok(Some(found));
        }
        pre_branch(rec, slot)
    }

    /// An operand: a constant of the current code, or a register.
    fn operand(&self, rec: &mut Recorder, operand: Operand) -> RecResult<Option<(IrRef, Num)>> {
        match operand.constant {
            Some(value) => constant(rec, value),
            None => self.read(rec, operand.slot),
        }
    }
}

/// The typed pre-branch Number in `slot`: `int` or `flt` (the IR type decides the kind of the
/// concrete value), or `None` for anything else.
fn pre_branch(rec: &mut Recorder, slot: usize) -> RecResult<Option<(IrRef, Num)>> {
    let value = rec.value(slot);
    if rec.holds_wide(slot) || !number(value) {
        return Ok(None);
    }
    let r = rec.get(slot)?;
    Ok(match rec.ty(r) {
        IrType::INT if value.is_int() => Some((r, Num::Int(value.as_int()))),
        IrType::FLT => Some((r, Num::Flt(if value.is_int() { value.as_int() as f64 } else { value.as_f64() }))),
        _ => None,
    })
}

/// A numeric constant.
fn constant(rec: &mut Recorder, value: Value) -> RecResult<Option<(IrRef, Num)>> {
    Ok(if value.is_int() {
        Some((rec.kint(value.as_int())?, Num::Int(value.as_int())))
    } else if value.is_float() {
        Some((rec.kflt(value.as_f64())?, Num::Flt(value.as_f64())))
    } else {
        None
    })
}

/// The ops an arm may hold.
const fn armable(op: Op) -> bool {
    matches!(
        op,
        Op::MOVE
            | Op::LOAD_SMALLINT
            | Op::LOAD_CONST
            | Op::JS_BINOP
            | Op::JS_BINOP_K
            | Op::JS_UNARY
            | Op::JS_SET_ELEM
    )
}

/// Walks an arm from `pc`: the end of its armable instructions (at most [`ARM_MAX`]).
fn walk(rec: &Recorder, mut pc: u32, end: u32) -> Option<u32> {
    let mut count = 0;
    while pc < end {
        let insn = decode(rec.code(), pc)?;
        if !armable(insn.op) {
            break;
        }
        count += 1;
        if count > ARM_MAX {
            return None;
        }
        pc = insn.next;
    }
    Some(pc)
}

/// The diamond of the forward branch `insn`, if it has one of the two shapes.
fn shape(rec: &Recorder, insn: &Insn) -> Option<Shape> {
    let target = insn.target();
    if target <= insn.next {
        return None;
    }
    let end = walk(rec, insn.next, target)?;
    if end == target {
        return Some(Shape {
            first: (insn.next, end),
            second: (target, target),
            join: target,
        });
    }
    let jump = decode(rec.code(), end)?;
    let join = jump.target();
    if jump.op != Op::JMP || jump.next != target || join <= target {
        return None;
    }
    (walk(rec, target, join)? == join).then_some(Shape {
        first: (insn.next, end),
        second: (target, join),
        join,
    })
}

/// Whether `slot` of the current frame is live on entry to `pc`.
fn live_at(rec: &Recorder, pc: u32, slot: usize) -> bool {
    let reg = slot as u32;
    if slot < rec.code.nlocals()
        && let Some((sets, row)) = js_local_row(rec.prune_js_locals, &rec.code, pc)
        && !sets.needs_input(row, reg)
    {
        return false;
    }
    rec.live.index_of(pc).is_none_or(|row| rec.live.contains(row, reg))
}

/// `JS_BR_CMP` `insn` of the Numbers `scratch` prepared (`Mode::Numeric`), if-converted when it
/// heads a diamond: true when recorded so, false (nothing emitted) to guard the outcome.
pub(super) fn compare(rec: &mut Recorder, insn: &Insn, scratch: Scratch) -> RecResult<bool> {
    if !matches!(scratch.mode, Mode::Numeric { .. }) || (scratch.x.is_const() && scratch.y.is_const()) {
        return Ok(false);
    }
    let op = cmp_op(branch_cmp_op(flags(insn.c)));
    let sense = flags(insn.c) & JS_BR_CMP_SENSE_BIT != 0;
    convert(rec, insn, sense, |rec| arith::numeric_predicate(rec, op, scratch.x, scratch.y))
}

/// `JS_BR_TRUTHY` `insn` of the operand [`super::truth`] prepared, as [`compare`].
pub(super) fn truth(rec: &mut Recorder, insn: &Insn, scratch: Scratch) -> RecResult<bool> {
    let Scratch { x, y, mode } = scratch;
    let predicate = match mode {
        Mode::Test => IrOp::CMPNE,
        // `|x| > 0`, ordered: false for both zeros and `NaN`.
        Mode::FloatTruth => IrOp::CMPLT,
        _ => return Ok(false),
    };
    if x.is_const() {
        return Ok(false);
    }
    let (a, b) = if predicate == IrOp::CMPLT { (y, x) } else { (x, y) };
    let sense = flags(insn.b) == JS_BR_IF_TRUE;
    convert(rec, insn, sense, |rec| rec.emit(predicate, IrType::BOOL, a.0, b.0))
}

/// If-converts the diamond of `insn`, which branches when its condition (made by `condition`)
/// is `sense`.
fn convert(
    rec: &mut Recorder,
    insn: &Insn,
    sense: bool,
    condition: impl FnOnce(&mut Recorder) -> RecResult<IrRef>,
) -> RecResult<bool> {
    if rec.js_join.is_some()
        || rec.elided.is_some()
        || rec.snap_override.is_some()
        || rec.generator().is_some()
    {
        return Ok(false);
    }
    let Some(shape) = shape(rec, insn) else {
        return Ok(false);
    };
    let mark = rec.ir.nins();
    let slots = rec.slots.clone();
    let (needsnap, stored) = (rec.needsnap, rec.stored);
    // Every guard of the arms takes the branch's own snapshot, the state before it (taken at
    // the first guard unless taken already): the slot map changes only after the last guard.
    let snaps = rec.ir.snaps().len() + usize::from(needsnap);
    let recorded = record(rec, &shape, sense, condition);
    if matches!(recorded, Ok(true)) && rec.ir.snaps().len() <= snaps {
        rec.js_join = Some(shape.join);
        return Ok(true);
    }
    rec.ir.rollback(mark);
    rec.slots = slots;
    rec.needsnap = needsnap;
    rec.stored = stored;
    Ok(false)
}

/// Records both arms of `shape` and merges them; false when an arm cannot be if-converted.
fn record(
    rec: &mut Recorder,
    shape: &Shape,
    sense: bool,
    condition: impl FnOnce(&mut Recorder) -> RecResult<IrRef>,
) -> RecResult<bool> {
    let cond = condition(rec)?;
    if cond.is_const() || rec.ty(cond) != IrType::BOOL {
        return Ok(false);
    }
    let (Some(first), Some(second)) = (arm(rec, shape.first)?, arm(rec, shape.second)?) else {
        return Ok(false);
    };
    // The fall-through arm runs when the condition is not `sense`: `SELECT` takes its value
    // first exactly when `sense` is false.
    let (when_true, when_false) = if sense { (&second, &first) } else { (&first, &second) };
    let mut merged = Vec::new();
    for &(slot, _, _) in first.writes.iter().chain(&second.writes) {
        if merged.iter().any(|&(s, _)| s == slot) {
            continue;
        }
        if !live_at(rec, shape.join, slot) {
            merged.push((slot, IrRef::NONE_OPERAND));
            continue;
        }
        let (Some((a, _)), Some((b, _))) = (when_true.read(rec, slot)?, when_false.read(rec, slot)?)
        else {
            return Ok(false);
        };
        let t = rec.ty(a);
        if t != rec.ty(b) {
            return Ok(false);
        }
        let r = if a == b {
            a
        } else {
            let pair = rec.emit(IrOp::CARG, IrType::NIL, a.0, b.0)?;
            rec.emit(IrOp::SELECT, t, cond.0, pair.0)?
        };
        merged.push((slot, r));
    }
    for store in &first.stores {
        typed::select_store(rec, store, cond, !sense)?;
    }
    for store in &second.stores {
        typed::select_store(rec, store, cond, sense)?;
    }
    for (slot, r) in merged {
        if r == IrRef::NONE_OPERAND {
            let index = rec.baseslot + slot;
            rec.put(index, r);
        } else {
            rec.set(slot, r);
        }
    }
    Ok(true)
}

/// Records the arm `[start, end)`; `None` when it holds something not if-convertible.
fn arm(rec: &mut Recorder, (start, end): (u32, u32)) -> RecResult<Option<Arm>> {
    let mut arm = Arm::default();
    let mut pc = start;
    while pc < end {
        let Some(insn) = decode(rec.code(), pc) else {
            return Ok(None);
        };
        if !step(rec, &mut arm, &insn)? {
            return Ok(None);
        }
        pc = insn.next;
    }
    Ok(Some(arm))
}

/// Records one arm instruction into `arm`; false when it is not if-convertible.
fn step(rec: &mut Recorder, arm: &mut Arm, insn: &Insn) -> RecResult<bool> {
    let result = match insn.op {
        Op::MOVE => arm.read(rec, insn.d as usize)?,
        Op::LOAD_SMALLINT => Some((rec.kint(insn.sd)?, Num::Int(insn.sd))),
        Op::LOAD_CONST => match rec.code().consts().get(insn.d as usize).copied() {
            Some(value) => constant(rec, value)?,
            None => None,
        },
        Op::JS_BINOP | Op::JS_BINOP_K => binop(rec, arm, insn)?,
        Op::JS_UNARY => unary(rec, arm, insn)?,
        Op::JS_SET_ELEM => return set_elem(rec, arm, insn),
        _ => None,
    };
    let Some((r, n)) = result else {
        return Ok(false);
    };
    arm.write(insn.a, r, n);
    Ok(true)
}

/// `JS_BINOP` / `JS_BINOP_K` on Numbers: `+ - * /` or a comparison.
fn binop(rec: &mut Recorder, arm: &Arm, insn: &Insn) -> RecResult<Option<(IrRef, Num)>> {
    let op = binop_op(insn);
    let x = Operand::reg(insn.b);
    let y = if insn.op == Op::JS_BINOP_K {
        Operand::konst(rec, insn.c)?
    } else {
        Operand::reg(insn.c)
    };
    let (x, y) = if insn.op == Op::JS_BINOP_K && insn.x & JS_BINOP_K_LEFT != 0 { (y, x) } else { (x, y) };
    if !matches!(op, JS_OP_ADD..=JS_OP_DIV | JS_OP_SEQ..=JS_OP_GE) {
        return Ok(None);
    }
    let (Some((rx, nx)), Some((ry, ny))) = (arm.operand(rec, x)?, arm.operand(rec, y)?) else {
        return Ok(None);
    };
    if matches!(nx, Num::Bool(_)) || matches!(ny, Num::Bool(_)) {
        return Ok(None);
    }
    if op >= JS_OP_SEQ {
        let (rx, ry, flt) = arith::unify(rec, rx, ry)?;
        let holds = match (flt, nx, ny) {
            (false, Num::Int(a), Num::Int(b)) => holds(cmp_op(op), a, b),
            _ => holds(cmp_op(op), nx.flt(), ny.flt()),
        };
        let r = arith::numeric_predicate(rec, cmp_op(op), rx, ry)?;
        return Ok(Some((r, Num::Bool(holds))));
    }
    if let (Num::Int(a), Num::Int(b)) = (nx, ny)
        && op != JS_OP_DIV
        && rec.ty(rx) == IrType::INT
        && rec.ty(ry) == IrType::INT
    {
        let Some(n) = int_result(op, a, b) else {
            return Ok(None);
        };
        let r = int_arithmetic(rec, op, rx, ry, a, b)?;
        let expected = if matches!(n, Num::Int(_)) { IrType::INT } else { IrType::FLT };
        return Ok((rec.ty(r) == expected).then_some((r, n)));
    }
    let fx = arith::to_flt(rec, rx)?;
    let fy = arith::to_flt(rec, ry)?;
    let (a, b) = (nx.flt(), ny.flt());
    let (ir, n) = match op {
        JS_OP_ADD => (IrOp::ADD, a + b),
        JS_OP_SUB => (IrOp::SUB, a - b),
        JS_OP_MUL => (IrOp::MUL, a * b),
        _ => (IrOp::DIV, a / b),
    };
    Ok(Some((rec.emit(ir, IrType::FLT, fx.0, fy.0)?, Num::Flt(n))))
}

/// `JS_UNARY` `+ - ++ --` of a Number.
fn unary(rec: &mut Recorder, arm: &Arm, insn: &Insn) -> RecResult<Option<(IrRef, Num)>> {
    let op = flags(insn.c);
    if !matches!(op, JS_UNARY_POS | JS_UNARY_TONUMERIC | JS_UNARY_NEG | JS_UNARY_INC | JS_UNARY_DEC) {
        return Ok(None);
    }
    let Some((x, n)) = arm.read(rec, insn.b)? else {
        return Ok(None);
    };
    Ok(match (op, n) {
        (_, Num::Bool(_)) => None,
        (JS_UNARY_POS | JS_UNARY_TONUMERIC, _) => Some((x, n)),
        // `-0` and `-INT_MIN` are no immediates.
        (JS_UNARY_NEG, Num::Int(0 | Value::INT_MIN)) => None,
        (JS_UNARY_NEG, Num::Int(a)) => {
            let zero = rec.kint(0)?;
            rec.guard(IrOp::NE, x, zero)?;
            Some((rec.emit(IrOp::NEG, IrType::INT.guarded(), x.0, 0)?, Num::Int(-a)))
        }
        (JS_UNARY_NEG, _) => Some((rec.emit(IrOp::NEG, IrType::FLT, x.0, 0)?, Num::Flt(-n.flt()))),
        (_, Num::Int(a)) => {
            let op = if op == JS_UNARY_INC { JS_OP_ADD } else { JS_OP_SUB };
            let Some(result) = int_result(op, a, 1) else {
                return Ok(None);
            };
            let one = rec.kint(1)?;
            let r = int_arithmetic(rec, op, x, one, a, 1)?;
            (rec.ty(r) == if matches!(result, Num::Int(_)) { IrType::INT } else { IrType::FLT })
                .then_some((r, result))
        }
        (_, Num::Flt(a)) => {
            let (ir, value) = if op == JS_UNARY_INC { (IrOp::ADD, a + 1.0) } else { (IrOp::SUB, a - 1.0) };
            let one = rec.kflt(1.0)?;
            Some((rec.emit(ir, IrType::FLT, x.0, one.0)?, Num::Flt(value)))
        }
    })
}

/// The outcome of the comparison `op` of `a` and `b` (IEEE: unordered only `!=` holds).
fn holds<T: PartialOrd>(op: CmpOp, a: T, b: T) -> bool {
    match op {
        CmpOp::Eq => a == b,
        CmpOp::Ne => a != b,
        CmpOp::Lt => a < b,
        CmpOp::Le => a <= b,
        CmpOp::Gt => a > b,
        _ => a >= b,
    }
}

/// The Number [`int_arithmetic`] computes for the immediates `a` and `b`: an immediate, `-0`
/// of a zero product with a negative factor, or the binary64 value beyond the immediates.
fn int_result(op: u32, a: i64, b: i64) -> Option<Num> {
    let exact = match op {
        JS_OP_ADD => a.checked_add(b),
        JS_OP_SUB => a.checked_sub(b),
        _ => a.checked_mul(b),
    };
    Some(match exact {
        Some(0) if op == JS_OP_MUL && (a < 0 || b < 0) => Num::Flt(-0.0),
        Some(exact) if Value::int(exact).is_some() => Num::Int(exact),
        Some(exact) if exact.unsigned_abs() <= 1 << 53 => Num::Flt(exact as f64),
        _ if op == JS_OP_MUL => Num::Flt(a as f64 * b as f64),
        _ => return None,
    })
}

/// `JS_SET_ELEM A, B, C` (`R[B][R[C]] = R[A]`) on a typed array the arm does not write, with
/// an `int` index inside it and a Number value.
fn set_elem(rec: &mut Recorder, arm: &mut Arm, insn: &Insn) -> RecResult<bool> {
    if arm.written(insn.b).is_some() {
        return Ok(false);
    }
    let object = rec.value(insn.b);
    let (Some((index, Num::Int(at))), Some((value, n))) = (arm.read(rec, insn.c)?, arm.read(rec, insn.a)?)
    else {
        return Ok(false);
    };
    if rec.ty(index) != IrType::INT || matches!(n, Num::Bool(_)) {
        return Ok(false);
    }
    match typed::arm_store(rec, insn.b, object, index, at, value)? {
        Some(store) => {
            arm.stores.push(store);
            Ok(true)
        }
        None => Ok(false),
    }
}
