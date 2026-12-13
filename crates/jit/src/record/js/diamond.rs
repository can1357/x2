//! If-conversion of small numeric diamonds and tails (`JS_BR_CMP` on two Numbers or an
//! equality of two strings the lowering reduced to integers, `JS_BR_TRUTHY`): both
//! successors of a branch are recorded as straight-line IR and their results merged with
//! `SELECT`, instead of a guard on the observed outcome whose other side exits.
//!
//! - A diamond, forward in the current frame: `BR -> T; arm1; JMP J; T: arm2; J:` or
//!   `BR -> J; arm1; J:`. An arm holds at most [`ARM_MAX`] of `MOVE`, `LOAD_SMALLINT`, a
//!   numeric `LOAD_CONST`, `JS_BINOP`/`JS_BINOP_K` `+ - * /` and comparisons on Numbers,
//!   `JS_UNARY` `+ - ++ --` of a Number, typed-array element loads and (outside a tail)
//!   element stores, with `int` indices inside their views in this recording. A slot either
//!   arm writes that is live at the join gets `SELECT(cond, a, b)` of the two arms' values
//!   (the value before the branch for an arm that leaves it alone); both must have one IR
//!   type. A dead one is forgotten. Element stores wait for every guard of both arms: arms
//!   that store the same elements in the same order select each element's value and store
//!   it once; otherwise each store becomes load, select, store of the raw element (the
//!   untaken arm writes it back). A load after a store in its own arm reads memory as it was
//!   before the branch, so it must read another buffer: the views' cells are guarded apart.
//! - A tail, in an inlined function: the branch's successors run, forward, to `RETURN`s of
//!   Numbers or bools within [`TAIL_MAX`] instructions in all. Besides the arm ops they may
//!   hold diamonds, further such branches, `JMP`, `LOAD_GLOBAL`, `LOAD_CELL` and a call of
//!   `Math.fround` or `Math.sqrt`. The returned value is the `SELECT` chain of the branches;
//!   a successor that cannot be converted and that this recording does not take is left
//!   behind a guard (`rounded === Infinity`).
//! - Every value is computed concretely too, for the successors that do not run, so each
//!   lowering decision (int overflow, store bounds, the guarded successor) holds for this
//!   recording. Every guard takes the branch's own snapshot: an exit resumes at the branch
//!   with the state before it, and the interpreter evaluates everything again.
//! - Anything else (another op, a non-Number operand, an index out of bounds, a snapshot,
//!   mismatched types) rolls the IR and the slot map back and the branch records as usual.
//!
//! While the interpreter runs the successor it took, the recorder records nothing until the
//! frame reaches the join, or the `RETURN` whose register then holds the merged value
//! ([`Skip`]).

use abi::{CmpOp, Op, Value};
use compiler::CellSource;
use compiler::opflags::{
    JS_BINOP_K_LEFT, JS_BR_CMP_CONST, JS_BR_CMP_CONST_LEFT, JS_BR_CMP_SENSE_BIT, JS_BR_IF_TRUE,
    JS_OP_ADD, JS_OP_DIV, JS_OP_GE, JS_OP_MUL, JS_OP_SEQ, JS_OP_SUB, JS_UNARY_DEC, JS_UNARY_INC,
    JS_UNARY_NEG, JS_UNARY_POS, JS_UNARY_TONUMERIC,
};
use objects::Gc;
use objects::descr::{self, NativeEntry};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use vm::function::frame_function;
use vm::js_runtime::JsLeaf;

use super::{Operand, binop_op, branch_cmp_op, cmp_op, flags, int_arithmetic, negated, number, typed};
use crate::ir::ops::{FPM_SQRT, conv_mode};
use crate::ir::{IrOp, IrRef, IrType};
use crate::record::{
    Insn, RecResult, Recorder, access, arith, calls, decode, js_local_row, value_type,
};

/// The most instructions a diamond's arm may hold.
const ARM_MAX: usize = 16;

/// The most instructions a tail may hold, every successor counted.
const TAIL_MAX: usize = 64;

/// What the recorder skips after an if-converted branch, while the interpreter runs the
/// successor it took.
#[derive(Clone, Copy, Debug)]
pub(in crate::record) enum Skip {
    /// Everything up to the join, where recording goes on.
    Join(u32),
    /// Everything up to the frame's `RETURN`, whose register holds this merged value.
    Return(IrRef),
}

/// A concrete value of the IR type of its ref.
#[derive(Clone, Copy)]
enum Num {
    Int(i64),
    Flt(f64),
    Bool(bool),
    /// Another value (a loaded callee), its ref of any type.
    Other(Value),
}

impl Num {
    fn flt(self) -> f64 {
        match self {
            Self::Int(i) => i as f64,
            Self::Flt(f) => f,
            Self::Bool(b) => f64::from(u8::from(b)),
            Self::Other(_) => f64::NAN,
        }
    }

    /// An `int` or `flt`.
    const fn number(self) -> bool {
        matches!(self, Self::Int(_) | Self::Flt(_))
    }

    /// A Number or a bool: what a `SELECT` merges.
    const fn primitive(self) -> bool {
        !matches!(self, Self::Other(_))
    }
}

/// The slots a converted region wrote, over the frame's state before its branch: the last
/// value of each (`IrRef::NONE_OPERAND`: dead, forgotten).
#[derive(Clone, Default)]
struct State {
    slots: Vec<(usize, IrRef, Num)>,
    /// The element stores of the arm, in order, each with its receiver's value.
    stores: Vec<(typed::ArmStore, Value)>,
}

impl State {
    fn write(&mut self, slot: usize, r: IrRef, n: Num) {
        match self.slots.iter_mut().find(|w| w.0 == slot) {
            Some(w) => *w = (slot, r, n),
            None => self.slots.push((slot, r, n)),
        }
    }

    /// The value of `slot`: the region's write, else the typed Number (or computed bool, or
    /// Number-kind typed array) before the branch.
    fn read(&self, rec: &mut Recorder, slot: usize) -> RecResult<Option<(IrRef, Num)>> {
        if let Some(&(_, r, n)) = self.slots.iter().find(|w| w.0 == slot) {
            return Ok((r != IrRef::NONE_OPERAND).then_some((r, n)));
        }
        let value = rec.value(slot);
        if typed::number_array(&value).is_some() {
            let r = rec.get(slot)?;
            return Ok((rec.ty(r) == IrType::OBJ).then_some((r, Num::Other(value))));
        }
        if value.is_bool() && rec.peek(slot).is_some_and(|r| rec.ty(r) == IrType::BOOL) {
            return Ok(Some((rec.get(slot)?, Num::Bool(value.as_bool()))));
        }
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

    /// An operand: a constant of the current code, or a register.
    fn operand(&self, rec: &mut Recorder, operand: Operand) -> RecResult<Option<(IrRef, Num)>> {
        match operand.constant {
            Some(value) => constant(rec, value),
            None => self.read(rec, operand.slot),
        }
    }

    /// A Number operand.
    fn number(&self, rec: &mut Recorder, operand: Operand) -> RecResult<Option<(IrRef, Num)>> {
        Ok(self.operand(rec, operand)?.filter(|&(_, n)| n.number()))
    }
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

/// What the ordinary lowering of a branch prepared for its test.
#[derive(Clone, Copy)]
pub(super) enum Prepared {
    /// Nothing: the test reads Numbers or a bool from the region's values.
    Nothing,
    /// Two `int`s or `i64`s equal exactly when the strings a `JS_BR_CMP` `===`, `!==`, `==`
    /// or `!=` compares are ([`access::str_equal`]: the units of one-character strings, …).
    StrEqual(IrRef, IrRef),
}

/// The test of a branch: its `bool` condition, the guards that it holds or not, its concrete
/// outcome now, and the outcome the branch jumps on.
struct Test {
    cond: IrRef,
    /// The guard compare (and operands) that the condition holds, and the one that it fails.
    holds: (IrOp, IrRef, IrRef),
    fails: (IrOp, IrRef, IrRef),
    now: bool,
    sense: bool,
}

/// The test of the branch `insn` on the region's values or what its lowering `prepared`;
/// `None` for a test of anything else.
fn test(rec: &mut Recorder, state: &State, insn: &Insn, prepared: Prepared) -> RecResult<Option<Test>> {
    if insn.op == Op::JS_BR_TRUTHY {
        let sense = flags(insn.b) == JS_BR_IF_TRUE;
        let Some((x, n)) = state.read(rec, insn.a)? else {
            return Ok(None);
        };
        return Ok(Some(match n {
            Num::Bool(b) => {
                let int = rec.emit(IrOp::CONV, IrType::INT, x.0, conv_mode(IrType::BOOL, IrType::INT))?;
                let zero = rec.kint(0)?;
                Test { cond: x, holds: (IrOp::NE, int, zero), fails: (IrOp::EQ, int, zero), now: b, sense }
            }
            Num::Int(i) => {
                let zero = rec.kint(0)?;
                let cond = rec.emit(IrOp::CMPNE, IrType::BOOL, x.0, zero.0)?;
                Test { cond, holds: (IrOp::NE, x, zero), fails: (IrOp::EQ, x, zero), now: i != 0, sense }
            }
            Num::Flt(f) => {
                // `|x| > 0`, ordered: false for both zeros and `NaN`.
                let abs = rec.emit(IrOp::ABS, IrType::FLT, x.0, 0)?;
                let zero = rec.kflt(0.0)?;
                let cond = rec.emit(IrOp::CMPLT, IrType::BOOL, zero.0, abs.0)?;
                Test { cond, holds: (IrOp::GT, abs, zero), fails: (IrOp::ULE, abs, zero), now: f.abs() > 0.0, sense }
            }
            Num::Other(_) => return Ok(None),
        }));
    }
    if insn.op != Op::JS_BR_CMP {
        return Ok(None);
    }
    let f = flags(insn.c);
    let op = cmp_op(branch_cmp_op(f));
    let x = Operand::reg(insn.a);
    let y = if f & JS_BR_CMP_CONST != 0 { Operand::konst(rec, insn.b)? } else { Operand::reg(insn.b) };
    let (x, y) = if f & JS_BR_CMP_CONST_LEFT != 0 { (y, x) } else { (x, y) };
    if let Prepared::StrEqual(a, b) = prepared {
        return str_test(rec, (x, y), (a, b), f);
    }
    let (Some((rx, nx)), Some((ry, ny))) = (state.number(rec, x)?, state.number(rec, y)?) else {
        return Ok(None);
    };
    if rx.is_const() && ry.is_const() {
        return Ok(None);
    }
    let (rx, ry, flt) = arith::unify(rec, rx, ry)?;
    let now = compare(op, flt, nx, ny);
    let cond = arith::numeric_predicate(rec, op, rx, ry)?;
    Ok(Some(Test {
        cond,
        holds: (arith::compare_guard(op, flt, true), rx, ry),
        fails: (arith::compare_guard(op, flt, false), rx, ry),
        now,
        sense: f & JS_BR_CMP_SENSE_BIT != 0,
    }))
}

/// The test of a string (in)equality `JS_BR_CMP` with flags `f` on the operands `x` and `y`,
/// whose lowering reduced it to the equality of the integers `a` and `b`.
fn str_test(rec: &mut Recorder, (x, y): (Operand, Operand), (a, b): (IrRef, IrRef), f: u32) -> RecResult<Option<Test>> {
    let t = rec.ty(a).base();
    let (Some(sx), Some(sy)) = (Gc::<Str>::exact(x.value(rec)), Gc::<Str>::exact(y.value(rec))) else {
        return Ok(None);
    };
    if !matches!(t, IrType::INT | IrType::I64) || rec.ty(b).base() != t || (a.is_const() && b.is_const()) {
        return Ok(None);
    }
    let negated = negated(branch_cmp_op(f));
    let (on, off, cmp) = if negated {
        (IrOp::NE, IrOp::EQ, IrOp::CMPNE)
    } else {
        (IrOp::EQ, IrOp::NE, IrOp::CMPEQ)
    };
    Ok(Some(Test {
        cond: rec.emit(cmp, IrType::BOOL, a.0, b.0)?,
        holds: (on, a, b),
        fails: (off, a, b),
        now: string::eq(sx, sy) != negated,
        sense: f & JS_BR_CMP_SENSE_BIT != 0,
    }))
}

/// The concrete comparison `op` of two Numbers, in `flt` when `flt`.
fn compare(op: CmpOp, flt: bool, x: Num, y: Num) -> bool {
    match (flt, x, y) {
        (false, Num::Int(a), Num::Int(b)) => holds(op, a, b),
        _ => holds(op, x.flt(), y.flt()),
    }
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

/// `SELECT(cond, a, b)`, or `a` itself when both are one ref.
fn select(rec: &mut Recorder, cond: IrRef, a: IrRef, b: IrRef) -> RecResult<IrRef> {
    if a == b {
        return Ok(a);
    }
    let t = rec.ty(a);
    let pair = rec.emit(IrOp::CARG, IrType::NIL, a.0, b.0)?;
    rec.emit(IrOp::SELECT, t, cond.0, pair.0)
}

// ── shapes ──────────────────────────────────────────────────────────────────────────

/// The ops a diamond's arm may hold.
const fn armable(op: Op) -> bool {
    matches!(
        op,
        Op::MOVE
            | Op::LOAD_SMALLINT
            | Op::LOAD_CONST
            | Op::JS_BINOP
            | Op::JS_BINOP_K
            | Op::JS_UNARY
            | Op::JS_GET_ELEM
            | Op::JS_SET_ELEM
    )
}

/// The word offsets of a diamond: each arm's first and end (exclusive, its `JMP` excluded),
/// and the join.
struct Shape {
    first: (u32, u32),
    second: (u32, u32),
    join: u32,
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

/// Whether the current frame is an inlined function's whose `RETURN` only hands its value to
/// the caller's register.
fn plain_inlined(rec: &Recorder) -> bool {
    rec.consumer.is_none()
        && rec.frames.last().is_some_and(|frame| {
            frame.plain_return()
                && frame.generator.is_none()
                && frame.instance.is_none()
                && frame.operator.is_none()
                && frame.asend.is_none()
                && !frame.task
        })
}

// ── entry ───────────────────────────────────────────────────────────────────────────

/// If-converts the branch `insn` (a `JS_BR_CMP` or `JS_BR_TRUTHY` the ordinary lowering
/// `prepared`) when it heads a diamond or a tail: true when recorded so, false (nothing
/// emitted) to guard the outcome.
pub(super) fn branch(rec: &mut Recorder, insn: &Insn, prepared: Prepared) -> RecResult<bool> {
    if rec.js_skip.is_some()
        || rec.elided.is_some()
        || rec.snap_override.is_some()
        || rec.generator().is_some()
        || insn.target() <= insn.next
    {
        return Ok(false);
    }
    let mark = rec.ir.nins();
    let slots = rec.slots.clone();
    let (needsnap, stored, generic) = (rec.needsnap, rec.stored, rec.generic);
    // Every guard of the region takes the branch's own snapshot, the state before it (taken at
    // the first guard unless taken already): the slot map changes only after the last guard.
    let snaps = rec.ir.snaps().len() + usize::from(needsnap);
    let converted = convert(rec, insn, prepared);
    if let Ok(Some(skip)) = converted
        && rec.ir.snaps().len() <= snaps
        && !rec.generic
    {
        rec.js_skip = Some(skip);
        return Ok(true);
    }
    rec.ir.rollback(mark);
    rec.slots = slots;
    rec.needsnap = needsnap;
    rec.stored = stored;
    rec.generic = generic;
    Ok(false)
}

/// Records the diamond or tail of `insn`; `None` when it has neither or it cannot convert.
fn convert(rec: &mut Recorder, insn: &Insn, prepared: Prepared) -> RecResult<Option<Skip>> {
    let mut state = State::default();
    let Some(test) = test(rec, &state, insn, prepared)? else {
        return Ok(None);
    };
    if test.cond.is_const() || rec.ty(test.cond) != IrType::BOOL {
        return Ok(None);
    }
    if let Some(shape) = shape(rec, insn) {
        if !diamond(rec, &mut state, &shape, &test, true)? {
            return Ok(None);
        }
        for (slot, r, _) in state.slots {
            if r == IrRef::NONE_OPERAND {
                let index = rec.baseslot + slot;
                rec.put(index, r);
            } else {
                rec.set(slot, r);
            }
        }
        return Ok(Some(Skip::Join(shape.join)));
    }
    if !plain_inlined(rec) {
        return Ok(None);
    }
    let mut budget = TAIL_MAX;
    Ok(split(rec, &mut budget, &state, insn, &test)?.map(|(r, _)| Skip::Return(r)))
}

// ── diamonds ────────────────────────────────────────────────────────────────────────

/// Records both arms of `shape` over `state` and merges them into it; false when an arm
/// cannot be if-converted. Element stores only when `stores` (no enclosing condition).
fn diamond(rec: &mut Recorder, state: &mut State, shape: &Shape, test: &Test, stores: bool) -> RecResult<bool> {
    let (mut first, mut second) = (state.clone(), state.clone());
    let mut written = Vec::new();
    for (arm, range) in [(&mut first, shape.first), (&mut second, shape.second)] {
        let mut pc = range.0;
        while pc < range.1 {
            let Some(insn) = decode(rec.code(), pc) else {
                return Ok(false);
            };
            if insn.op == Op::JS_SET_ELEM {
                match set_elem(rec, arm, &insn)? {
                    Some(store) if stores => arm.stores.push(store),
                    _ => return Ok(false),
                }
            } else if step(rec, arm, &insn)? {
                written.push(insn.a);
            } else {
                return Ok(false);
            }
            pc = insn.next;
        }
    }
    // The fall-through arm runs when the condition is not `sense`: `SELECT` takes its value
    // first exactly when `sense` is false.
    let (when_true, when_false) = if test.sense { (&second, &first) } else { (&first, &second) };
    let mut merged = Vec::new();
    for slot in written {
        if merged.iter().any(|&(s, _, _)| s == slot) {
            continue;
        }
        if !live_at(rec, shape.join, slot) {
            merged.push((slot, IrRef::NONE_OPERAND, Num::Int(0)));
            continue;
        }
        let (Some((a, na)), Some((b, nb))) = (when_true.read(rec, slot)?, when_false.read(rec, slot)?) else {
            return Ok(false);
        };
        if !na.primitive() || !nb.primitive() || rec.ty(a) != rec.ty(b) {
            return Ok(false);
        }
        let n = if test.now { na } else { nb };
        merged.push((slot, select(rec, test.cond, a, b)?, n));
    }
    // The fall-through arm's stores take effect when the condition is not `sense`. Arms that
    // write the same elements in the same order select each value and store it once; others
    // write back the element they leave alone.
    let paired = first.stores.len() == second.stores.len()
        && first.stores.iter().zip(&second.stores).all(|((a, _), (b, _))| a.same_element(b));
    if paired {
        for ((fall, _), (jump, _)) in first.stores.iter().zip(&second.stores) {
            typed::select_pair(rec, fall, jump, test.cond, test.sense)?;
        }
    } else {
        for ((store, _), when) in first.stores.iter().map(|s| (s, !test.sense)).chain(second.stores.iter().map(|s| (s, test.sense))) {
            typed::select_store(rec, store, test.cond, when)?;
        }
    }
    for (slot, r, n) in merged {
        state.write(slot, r, n);
    }
    Ok(true)
}

/// Records one arm instruction into `state`; false when it is not if-convertible.
fn step(rec: &mut Recorder, state: &mut State, insn: &Insn) -> RecResult<bool> {
    let result = match insn.op {
        Op::MOVE => state.read(rec, insn.d as usize)?,
        Op::LOAD_SMALLINT => Some((rec.kint(insn.sd)?, Num::Int(insn.sd))),
        Op::LOAD_CONST => match rec.code().consts().get(insn.d as usize).copied() {
            Some(value) => constant(rec, value)?,
            None => None,
        },
        Op::JS_BINOP | Op::JS_BINOP_K => binop(rec, state, insn)?,
        Op::JS_UNARY => unary(rec, state, insn)?,
        Op::JS_GET_ELEM => get_elem(rec, state, insn)?,
        _ => None,
    };
    let Some((r, n)) = result else {
        return Ok(false);
    };
    state.write(insn.a, r, n);
    Ok(true)
}

/// `JS_BINOP` / `JS_BINOP_K` on Numbers: `+ - * /` or a comparison.
fn binop(rec: &mut Recorder, state: &State, insn: &Insn) -> RecResult<Option<(IrRef, Num)>> {
    let op = binop_op(insn);
    if !matches!(op, JS_OP_ADD..=JS_OP_DIV | JS_OP_SEQ..=JS_OP_GE) {
        return Ok(None);
    }
    let x = Operand::reg(insn.b);
    let y = if insn.op == Op::JS_BINOP_K {
        Operand::konst(rec, insn.c)?
    } else {
        Operand::reg(insn.c)
    };
    let (x, y) = if insn.op == Op::JS_BINOP_K && insn.x & JS_BINOP_K_LEFT != 0 { (y, x) } else { (x, y) };
    let (Some((rx, nx)), Some((ry, ny))) = (state.number(rec, x)?, state.number(rec, y)?) else {
        return Ok(None);
    };
    if op >= JS_OP_SEQ {
        let (rx, ry, flt) = arith::unify(rec, rx, ry)?;
        let now = compare(cmp_op(op), flt, nx, ny);
        let r = arith::numeric_predicate(rec, cmp_op(op), rx, ry)?;
        return Ok(Some((r, Num::Bool(now))));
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
fn unary(rec: &mut Recorder, state: &State, insn: &Insn) -> RecResult<Option<(IrRef, Num)>> {
    let op = flags(insn.c);
    if !matches!(op, JS_UNARY_POS | JS_UNARY_TONUMERIC | JS_UNARY_NEG | JS_UNARY_INC | JS_UNARY_DEC) {
        return Ok(None);
    }
    let Some((x, n)) = state.number(rec, Operand::reg(insn.b))? else {
        return Ok(None);
    };
    Ok(match (op, n) {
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
        (_, _) => {
            let a = n.flt();
            let (ir, value) = if op == JS_UNARY_INC { (IrOp::ADD, a + 1.0) } else { (IrOp::SUB, a - 1.0) };
            let one = rec.kflt(1.0)?;
            Some((rec.emit(ir, IrType::FLT, x.0, one.0)?, Num::Flt(value)))
        }
    })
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

/// `JS_SET_ELEM A, B, C` (`R[B][R[C]] = R[A]`) on a Number-kind typed array, with an `int`
/// index inside it and a Number value: the prepared store and its receiver.
fn set_elem(rec: &mut Recorder, state: &State, insn: &Insn) -> RecResult<Option<(typed::ArmStore, Value)>> {
    let (Some((receiver, Num::Other(object))), Some((index, Num::Int(at))), Some((value, n))) =
        (state.read(rec, insn.b)?, state.read(rec, insn.c)?, state.read(rec, insn.a)?)
    else {
        return Ok(None);
    };
    if rec.ty(index) != IrType::INT || !n.number() {
        return Ok(None);
    }
    Ok(typed::arm_store(rec, receiver, object, index, at, value)?.map(|store| (store, object)))
}

/// `JS_GET_ELEM A, B, C` (`R[A] = R[B][R[C]]`) of a Number-kind typed array with an `int`
/// index inside it. An element the arm stored before may not alias it: the load reads
/// memory as it was before the branch, so it must be another buffer (guarded).
fn get_elem(rec: &mut Recorder, state: &State, insn: &Insn) -> RecResult<Option<(IrRef, Num)>> {
    let (Some((receiver, Num::Other(object))), Some((index, Num::Int(at)))) =
        (state.read(rec, insn.b)?, state.read(rec, insn.c)?)
    else {
        return Ok(None);
    };
    if rec.ty(index) != IrType::INT {
        return Ok(None);
    }
    for (store, stored) in &state.stores {
        if !typed::apart(rec, store, *stored, receiver, object)? {
            return Ok(None);
        }
    }
    let Some((r, value)) = typed::arm_load(rec, receiver, object, index, at)? else {
        return Ok(None);
    };
    Ok(Some((r, if value.is_int() { Num::Int(value.as_int()) } else { Num::Flt(value.as_f64()) })))
}

// ── tails ───────────────────────────────────────────────────────────────────────────

/// The value the tail from `pc` returns, over `state`; `None` when it cannot convert.
fn tail(rec: &mut Recorder, budget: &mut usize, mut state: State, mut pc: u32) -> RecResult<Option<(IrRef, Num)>> {
    loop {
        let Some(insn) = decode(rec.code(), pc) else {
            return Ok(None);
        };
        let Some(left) = budget.checked_sub(1) else {
            return Ok(None);
        };
        *budget = left;
        match insn.op {
            Op::RETURN => return Ok(state.read(rec, insn.a)?.filter(|&(_, n)| n.primitive())),
            Op::JMP if insn.target() > pc => {
                pc = insn.target();
                continue;
            }
            Op::JS_BR_CMP | Op::JS_BR_TRUTHY if insn.target() > insn.next => {
                let Some(test) =
                    test(rec, &state, &insn, Prepared::Nothing)?.filter(|test| rec.ty(test.cond) == IrType::BOOL)
                else {
                    return Ok(None);
                };
                if let Some(shape) = shape(rec, &insn) {
                    if !diamond(rec, &mut state, &shape, &test, false)? {
                        return Ok(None);
                    }
                    pc = shape.join;
                    continue;
                }
                return split(rec, budget, &state, &insn, &test);
            }
            Op::LOAD_GLOBAL => {
                if !global(rec, &mut state, &insn)? {
                    return Ok(None);
                }
            }
            Op::LOAD_CELL => {
                if !cell(rec, &mut state, &insn)? {
                    return Ok(None);
                }
            }
            Op::CALL => {
                if !call(rec, &mut state, &insn)? {
                    return Ok(None);
                }
            }
            Op::JS_SET_ELEM => return Ok(None),
            op if armable(op) => {
                if !step(rec, &mut state, &insn)? {
                    return Ok(None);
                }
            }
            _ => return Ok(None),
        }
        pc = insn.next;
    }
}

/// The value returned after the branch `insn` of `test`: the `SELECT` of both successors'
/// tails, or the one this recording takes behind a guard when the other cannot convert.
fn split(
    rec: &mut Recorder,
    budget: &mut usize,
    state: &State,
    insn: &Insn,
    test: &Test,
) -> RecResult<Option<(IrRef, Num)>> {
    let taken = test.now == test.sense;
    let mut successor = |rec: &mut Recorder, pc: u32| -> RecResult<Option<(IrRef, Num)>> {
        let (mark, slots, needsnap) = (rec.ir.nins(), rec.slots.clone(), rec.needsnap);
        let value = tail(rec, budget, state.clone(), pc)?;
        if value.is_none() {
            // The rollback drops the branch snapshot a guard of the tail may have taken: the
            // guard left behind takes it again (the state before the branch, not an older one
            // a store has since overtaken).
            rec.ir.rollback(mark);
            rec.slots = slots;
            rec.needsnap = needsnap;
            rec.generic = false;
        }
        Ok(value)
    };
    let fall = successor(rec, insn.next)?;
    let jump = successor(rec, insn.target())?;
    Ok(match (fall, jump) {
        (Some((a, _)), Some((b, _))) if rec.ty(a) != rec.ty(b) => None,
        (Some((a, na)), Some((b, nb))) => {
            let n = if taken { nb } else { na };
            let r = if test.sense { select(rec, test.cond, b, a)? } else { select(rec, test.cond, a, b)? };
            Some((r, n))
        }
        (Some(value), _) if !taken => {
            let (op, x, y) = if test.sense { test.fails } else { test.holds };
            rec.guard(op, x, y)?;
            Some(value)
        }
        (_, Some(value)) if taken => {
            let (op, x, y) = if test.sense { test.holds } else { test.fails };
            rec.guard(op, x, y)?;
            Some(value)
        }
        _ => None,
    })
}

/// Records `insn` through its ordinary lowering, which writes register A, and takes that ref
/// back out of the slot map; `None` when the lowering went through `CALLG`.
fn lowered(
    rec: &mut Recorder,
    insn: &Insn,
    lower: fn(&mut Recorder, &Insn) -> RecResult<()>,
) -> RecResult<Option<IrRef>> {
    let index = rec.baseslot + insn.a;
    let saved = rec.slots.get(index).copied().unwrap_or_default();
    lower(rec, insn)?;
    let r = rec.slots.get(index).copied().unwrap_or_default();
    rec.put(index, saved);
    Ok((!rec.generic && r != IrRef::NONE_OPERAND).then_some(r))
}

/// `LOAD_GLOBAL` of a Number (`Infinity`, `NaN`), through the ordinary cached load, unboxed.
fn global(rec: &mut Recorder, state: &mut State, insn: &Insn) -> RecResult<bool> {
    let Some(site) = rec.code().global_sites().get(insn.d as usize).copied() else {
        return Ok(false);
    };
    // SAFETY: every running frame's header holds an exact function.
    let function = unsafe { frame_function(access::frame_function_value(rec)) };
    let value = crate::helpers::global_lookup_now(function.globals(), function.builtins(), site.name);
    if !number(value) {
        return Ok(false);
    }
    let Some(r) = lowered(rec, insn, access::load_global)? else {
        return Ok(false);
    };
    let t = value_type(value);
    let r = match rec.ty(r) {
        IrType::VAL => rec.emit(IrOp::UNBOX, t.guarded(), r.0, 0)?,
        ty if ty == t => r,
        _ => return Ok(false),
    };
    let n = if value.is_int() { Num::Int(value.as_int()) } else { Num::Flt(value.as_f64()) };
    state.write(insn.a, r, n);
    Ok(true)
}

/// `LOAD_CELL` of a closure or frame cell or a captured value, through the ordinary load: its
/// contents (a callee).
fn cell(rec: &mut Recorder, state: &mut State, insn: &Insn) -> RecResult<bool> {
    let code = rec.code();
    let Some(desc) = code.cells().get(insn.d as usize).copied() else {
        return Ok(false);
    };
    let entry = |rec: &Recorder, entry: u32| {
        // SAFETY: every running frame's header holds an exact function.
        let function = unsafe { frame_function(access::frame_function_value(rec)) };
        Gc::<Tuple>::exact(function.closure()).and_then(|closure| tuple::item_at(closure, entry as usize))
    };
    let contents = |cell: Option<Value>| cell.and_then(Gc::<vm::cell::ClosureCell>::downcast).map(|cell| cell.get());
    let value = match desc.source {
        CellSource::Slot(slot) if !state.slots.iter().any(|w| w.0 == slot as usize) => {
            contents(Some(rec.value(slot as usize)))
        }
        CellSource::Closure(index) => contents(entry(rec, index)),
        CellSource::Value(index) => entry(rec, index),
        _ => None,
    };
    let Some(value) = value else {
        return Ok(false);
    };
    if value.is_unbound() {
        return Ok(false);
    }
    let Some(r) = lowered(rec, insn, access::load_cell)? else {
        return Ok(false);
    };
    state.write(insn.a, r, Num::Other(value));
    Ok(true)
}

/// `CALL A, B, #1` of `Math.fround` or `Math.sqrt` on a Number: the callee guarded as the
/// ordinary call guards it, the operation inline.
fn call(rec: &mut Recorder, state: &mut State, insn: &Insn) -> RecResult<bool> {
    let Some(callee_slot) = insn.b.checked_sub(2) else {
        return Ok(false);
    };
    if insn.c != 1 {
        return Ok(false);
    }
    let Some((callee, Num::Other(function))) = state.read(rec, callee_slot)? else {
        return Ok(false);
    };
    let leaf = JsLeaf::of(function);
    let Some(NativeEntry::Bound { def, .. }) = descr::native_entry(function) else {
        return Ok(false);
    };
    if !matches!(leaf, Some(JsLeaf::Fround | JsLeaf::Sqrt)) {
        return Ok(false);
    }
    let Some((x, n)) = state.number(rec, Operand::reg(insn.b))? else {
        return Ok(false);
    };
    let constant = calls::guard_identity(rec, callee, function)?;
    calls::guard_definition(rec, constant, def)?;
    let x = arith::to_flt(rec, x)?;
    let (r, result) = if leaf == Some(JsLeaf::Fround) {
        let bits = rec.emit(IrOp::F32PACK, IrType::U32, x.0, 0)?;
        (rec.emit(IrOp::F32UNPACK, IrType::FLT, bits.0, 0)?, f64::from(n.flt() as f32))
    } else {
        (rec.emit(IrOp::FPMATH, IrType::FLT, x.0, FPM_SQRT)?, n.flt().sqrt())
    };
    state.write(insn.a, r, Num::Flt(result));
    Ok(true)
}
