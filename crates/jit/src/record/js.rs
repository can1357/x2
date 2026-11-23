//! Recording the `JavaScript` opcodes (`JS_BINOP`, `JS_BINOP_K`, `JS_UNARY`, `JS_BR_TRUTHY`,
//! `JS_BR_CMP`, `JS_GET_PROP`, `JS_SET_PROP`, `JS_LOAD_METHOD`, `JS_GET_ELEM`,
//! `JS_SET_ELEM`) with `JavaScript` semantics; nothing here changes how a Python opcode
//! records.
//!
//! - Arithmetic on numbers (`int` strictly, never `bool`, or `flt`): `ADDOV SUBOV MULOV` while
//!   the interpreter's result stays an immediate int (`MULOV` also guards the sign of a zero
//!   product, `-0` being a float), else `flt` operations; `/` is an unguarded `flt` `DIV`;
//!   `%` is `MOD` for a non-negative dividend and positive divisor, else the `js_fmod`
//!   helper; `**` the `js_pow` helper. `str + str` reuses the `str_concat` lowering.
//! - The 32-bit bitwise operators widen to `i64` (`CONV int.i64`, or the pure `js_to_int32`
//!   helper of a float), operate on `i64` and truncate through `i32`/`u32`: no call, no
//!   overflow exit.
//! - Comparisons of numbers guard the observed outcome (unordered compares keep `NaN` right);
//!   strict and abstract (in)equality of other primitives and objects is settled by the
//!   operands' guarded types, `str_eq`, or the identity of the boxed objects.
//! - Truth tests follow `JavaScript`: objects are always true, `NaN` and `-0` false, a str by
//!   its length, `undefined` and `null` false.
//! - Small object literals: a fresh exact dict from its frozen template and SSA values.
//! - Properties and methods: own keys of exact dicts inline (shape, keys version, or `DPROBE`),
//!   `.length` of exact lists and of exact strs without astral characters, class-instance
//!   attributes/methods through the Python attribute/method probe (guarded by type version and
//!   shadow check); elements of exact lists at non-negative int indices (`undefined` past the
//!   end) and of exact dicts at str keys.
//!
//! Everything else runs through `CALLG`.

use abi::{CmpOp, Kind, Op, Value};
use compiler::CodeFlags;
use compiler::opflags::{
    JS_BR_CMP_SENSE_BIT, JS_BR_IF_TRUE, JS_OP_ADD, JS_OP_AEQ, JS_OP_ANE, JS_OP_BITAND,
    JS_OP_BITOR, JS_OP_BITXOR, JS_OP_DIV, JS_OP_GE, JS_OP_GT, JS_OP_LE, JS_OP_LT, JS_OP_MOD,
    JS_OP_MUL, JS_OP_POW, JS_OP_SEQ, JS_OP_SHL, JS_OP_SHR, JS_OP_SNE, JS_OP_SUB, JS_OP_USHR,
    JS_UNARY_BITNOT, JS_UNARY_BOOL, JS_UNARY_NEG, JS_UNARY_NOT, JS_UNARY_POS, JS_UNARY_TOSTRING,
    JS_UNARY_TYPEOF,
};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Gc, Slot, Type};
use vm::function::Function;
use vm::generator::AnyGen;

use crate::helpers;
use crate::ir::field::Field;
use crate::ir::ops::conv_mode;
use crate::ir::{IrBuf, IrOp, IrRef, IrType};
use crate::record::{Abort, Insn, Mode, Pending, RecResult, Recorder, Scratch, access, arith};
use crate::record::{generic, join};

/// An operand: a constant (`K` operand) or a register.
#[derive(Clone, Copy)]
struct Operand {
    /// The constant, for a `K` operand.
    constant: Option<Value>,
    /// The register (the constant's index for a `K` operand).
    slot: usize,
}

impl Operand {
    /// Register `slot`.
    const fn reg(slot: usize) -> Self {
        Self {
            constant: None,
            slot,
        }
    }

    /// Constant `index` of the current code.
    fn konst(rec: &Recorder, index: usize) -> RecResult<Self> {
        let value = rec
            .code()
            .consts()
            .get(index)
            .copied()
            .ok_or(Abort("constant out of range"))?;
        Ok(Self {
            constant: Some(value),
            slot: index,
        })
    }

    /// The operand's value now.
    fn value(self, rec: &Recorder) -> Value {
        self.constant.unwrap_or_else(|| rec.value(self.slot))
    }

    /// True for a register holding a wide int (`i64`).
    fn wide(self, rec: &Recorder) -> bool {
        self.constant.is_none() && rec.holds_wide(self.slot)
    }

    /// The typed operand: the constant, or the register guarded to its kind.
    fn load(self, rec: &mut Recorder) -> RecResult<IrRef> {
        match self.constant {
            Some(value) => rec.constant(value),
            None => rec.get(self.slot),
        }
    }
}

/// The `JavaScript` type of a value, as far as the recorder lowers it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum JsType {
    /// An immediate int or a float.
    Number,
    /// An exact `str`.
    String,
    /// `undefined`.
    Undefined,
    /// `null` (`None`).
    Null,
    /// A bool.
    Boolean,
    /// An exact dict, list, tuple or function, or another object.
    Object,
}

impl JsType {
    /// The type of `value`; `None` for values left to the runtime (big ints, other
    /// specials, str subclasses).
    fn of(value: Value) -> Option<Self> {
        Some(match value.kind() {
            Kind::Int | Kind::Float => Self::Number,
            Kind::Str if Gc::<Str>::exact(value).is_some() => Self::String,
            Kind::Bool => Self::Boolean,
            Kind::None => Self::Null,
            Kind::Special if value.is_undefined() => Self::Undefined,
            Kind::Dict | Kind::List | Kind::Tuple | Kind::Func | Kind::Obj => Self::Object,
            _ => return None,
        })
    }

    /// `null` or `undefined`.
    const fn nullish(self) -> bool {
        matches!(self, Self::Undefined | Self::Null)
    }
}

/// True for the values numeric lowerings take: immediate ints and floats (never bools).
const fn number(value: Value) -> bool {
    value.is_int() || value.is_float()
}

/// True for an exact `str`.
fn exact_str(value: Value) -> bool {
    Gc::<Str>::exact(value).is_some()
}

/// `CONV` of `r` from `from` to `to` (an unguarded conversion).
fn conv(rec: &mut Recorder, r: IrRef, from: IrType, to: IrType) -> RecResult<IrRef> {
    rec.emit(IrOp::CONV, to, r.0, conv_mode(from, to))
}

/// The `i64` (guarded back to `int`) as an `int`.
fn i64_to_int(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    rec.emit(
        IrOp::CONV,
        IrType::INT.guarded(),
        r.0,
        conv_mode(IrType::I64, IrType::INT),
    )
}

/// The number `r` (`int` or `flt`) as an `i64` whose low 32 bits are its `ToInt32`: the
/// widened `int`, or the `js_to_int32` helper of a float.
fn int32_input(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    if rec.ty(r) == IrType::FLT {
        helpers::call(rec, helpers::JS_TO_INT32, &[r])
    } else {
        conv(rec, r, IrType::INT, IrType::I64)
    }
}

/// The low 32 bits of the `i64` `r` as a signed 32-bit `int` (an `int32` result).
fn int32_result(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    let low = conv(rec, r, IrType::I64, IrType::I32)?;
    let wide = conv(rec, low, IrType::I32, IrType::I64)?;
    i64_to_int(rec, wide)
}

/// A flags operand (B or C) as the `u32` the `opflags` constants are.
fn flags(field: usize) -> u32 {
    u32::try_from(field).unwrap_or(u32::MAX)
}

/// Records a `JavaScript` instruction before it runs.
pub(super) fn before(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    match insn.op {
        Op::JS_BINOP | Op::JS_BINOP_K => binop(rec, insn),
        Op::JS_UNARY => unary(rec, insn),
        Op::JS_BR_TRUTHY => match truth(rec, insn.a)? {
            Some(scratch) => {
                rec.scratch = scratch;
                rec.pending = Pending::Js;
                Ok(())
            }
            None => generic::callg(rec, insn),
        },
        Op::JS_BR_CMP => {
            let op = JS_OP_SEQ + (flags(insn.c) >> 1);
            match compare(rec, op, Operand::reg(insn.a), Operand::reg(insn.b))? {
                Some(scratch) => {
                    rec.scratch = scratch;
                    rec.pending = Pending::Js;
                    Ok(())
                }
                None => generic::callg(rec, insn),
            }
        }
        Op::JS_BUILD_OBJECT => build_object(rec, insn),
        Op::JS_GET_PROP => get_prop(rec, insn),
        Op::JS_SET_PROP => set_prop(rec, insn),
        Op::JS_LOAD_METHOD => load_method(rec, insn),
        Op::JS_GET_ELEM => get_elem(rec, insn),
        Op::JS_SET_ELEM => set_elem(rec, insn),
        _ => generic::callg(rec, insn),
    }
}

/// Records the outcome of an instruction `before` left pending; `next` is where control went.
pub(super) fn after(rec: &mut Recorder, insn: &Insn, next: u32) -> RecResult<()> {
    match insn.op {
        Op::JS_BINOP | Op::JS_BINOP_K => {
            let result = rec.value(insn.a);
            if !result.is_bool() {
                return rec.generic_after(insn);
            }
            let holds = result.as_bool();
            guard_compare(rec, insn.x, holds)?;
            rec.set(insn.a, IrBuf::kbool(holds));
            Ok(())
        }
        Op::JS_UNARY => {
            let result = rec.value(insn.a);
            match flags(insn.c) {
                JS_UNARY_NOT | JS_UNARY_BOOL => {
                    if !result.is_bool() {
                        return Err(Abort("truth test without a bool"));
                    }
                    let result = result.as_bool();
                    guard_truth(rec, result ^ (flags(insn.c) == JS_UNARY_NOT))?;
                    rec.set(insn.a, IrBuf::kbool(result));
                    Ok(())
                }
                JS_UNARY_TYPEOF if exact_str(result) => {
                    // The operand's guarded type fixes the string.
                    let k = rec.constant(result)?;
                    rec.set(insn.a, k);
                    Ok(())
                }
                _ => rec.generic_after(insn),
            }
        }
        Op::JS_BR_TRUTHY => {
            let taken = next == insn.target();
            let truthy = taken == (flags(insn.b) == JS_BR_IF_TRUE);
            if !matches!(rec.scratch.mode, Mode::Known(_)) {
                branch_snapshot(rec, insn, taken)?;
            }
            guard_truth(rec, truthy)
        }
        Op::JS_BR_CMP => {
            let taken = next == insn.target();
            let holds = taken == (flags(insn.c) & JS_BR_CMP_SENSE_BIT != 0);
            if !matches!(rec.scratch.mode, Mode::Known(_)) {
                branch_snapshot(rec, insn, taken)?;
            }
            guard_compare(rec, JS_OP_SEQ + (flags(insn.c) >> 1), holds)
        }
        _ => Ok(()),
    }
}

/// Takes the snapshot of a branch's outcome guard at the successor not taken: the test has no
/// effect, so an exit goes on there instead of evaluating it again.
fn branch_snapshot(rec: &mut Recorder, insn: &Insn, taken: bool) -> RecResult<()> {
    let other = if taken { insn.next } else { insn.target() };
    rec.take_snapshot(other, 0)?;
    rec.needsnap = false;
    Ok(())
}

// ── binary operators ────────────────────────────────────────────────────────────────

/// `JS_BINOP` / `JS_BINOP_K`: `R[A] = R[B] op Y`, the operator in X.
fn binop(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let op = insn.x;
    let x = Operand::reg(insn.b);
    let y = if insn.op == Op::JS_BINOP_K {
        Operand::konst(rec, insn.c)?
    } else {
        Operand::reg(insn.c)
    };
    if x.wide(rec) || y.wide(rec) {
        return generic::callg(rec, insn);
    }
    let (vx, vy) = (x.value(rec), y.value(rec));
    match op {
        JS_OP_ADD if exact_str(vx) && exact_str(vy) => {
            let left = x.load(rec)?;
            let joined =
                access::str_concat_at(rec, insn, left, (x.constant, x.slot), (y.constant, y.slot))?;
            rec.set(insn.a, joined);
            Ok(())
        }
        JS_OP_ADD..=JS_OP_POW if number(vx) && number(vy) => {
            let r = arithmetic(rec, op, x, y)?;
            rec.set(insn.a, r);
            Ok(())
        }
        JS_OP_BITAND..=JS_OP_USHR if number(vx) && number(vy) => {
            let r = bitwise(rec, op, x, y)?;
            rec.set(insn.a, r);
            Ok(())
        }
        JS_OP_SEQ..=JS_OP_GE => match compare(rec, op, x, y)? {
            Some(scratch) => {
                rec.scratch = scratch;
                rec.pending = Pending::Js;
                Ok(())
            }
            None => generic::callg(rec, insn),
        },
        _ => generic::callg(rec, insn),
    }
}

/// `x op y` for `+ - * / % **` on numbers, as the interpreter computes it for the operands'
/// values now (an int result while it stays an immediate int, else a float).
fn arithmetic(rec: &mut Recorder, op: u32, x: Operand, y: Operand) -> RecResult<IrRef> {
    let (vx, vy) = (x.value(rec), y.value(rec));
    let (rx, ry) = (x.load(rec)?, y.load(rec)?);
    if vx.is_int() && vy.is_int() {
        let guarded = IrType::INT.guarded();
        let (a, b) = (vx.as_int(), vy.as_int());
        match op {
            JS_OP_ADD if vx.int_add(vy).is_some() => {
                return rec.emit(IrOp::ADDOV, guarded, rx.0, ry.0);
            }
            JS_OP_SUB if vx.int_sub(vy).is_some() => {
                return rec.emit(IrOp::SUBOV, guarded, rx.0, ry.0);
            }
            // A zero times a negative number is `-0`, a float.
            JS_OP_MUL if !((a == 0 && b < 0) || (b == 0 && a < 0)) => {
                if let Some(product) = vx.int_mul(vy) {
                    let r = rec.emit(IrOp::MULOV, guarded, rx.0, ry.0)?;
                    let zero = rec.kint(0)?;
                    if product.as_int() == 0 {
                        // A zero product stays `+0` while neither operand is negative.
                        let either = rec.emit(IrOp::BOR, IrType::INT, rx.0, ry.0)?;
                        rec.guard(IrOp::GE, either, zero)?;
                    } else {
                        rec.guard(IrOp::NE, r, zero)?;
                    }
                    return Ok(r);
                }
            }
            // Python's floored `%` is `JavaScript`'s truncated one for these signs.
            JS_OP_MOD if a >= 0 && b > 0 => {
                let zero = rec.kint(0)?;
                rec.guard(IrOp::GE, rx, zero)?;
                rec.guard(IrOp::GT, ry, zero)?;
                return rec.emit(IrOp::MOD, guarded, rx.0, ry.0);
            }
            _ => {}
        }
    }
    let fx = arith::to_flt(rec, rx)?;
    let fy = arith::to_flt(rec, ry)?;
    match op {
        JS_OP_ADD => rec.emit(IrOp::ADD, IrType::FLT, fx.0, fy.0),
        JS_OP_SUB => rec.emit(IrOp::SUB, IrType::FLT, fx.0, fy.0),
        JS_OP_MUL => rec.emit(IrOp::MUL, IrType::FLT, fx.0, fy.0),
        // IEEE division: `x / 0` is an infinity or `NaN`, no guard.
        JS_OP_DIV => rec.emit(IrOp::DIV, IrType::FLT, fx.0, fy.0),
        JS_OP_MOD => helpers::call(rec, helpers::JS_FMOD, &[fx, fy]),
        _ => helpers::call(rec, helpers::JS_POW, &[fx, fy]),
    }
}

/// `x op y` for `& | ^ << >> >>>` on numbers: `ToInt32` of each (`ToUint32` of a `>>>`
/// left operand), the operation on `i64`, the 32-bit result as an `int`.
fn bitwise(rec: &mut Recorder, op: u32, x: Operand, y: Operand) -> RecResult<IrRef> {
    let (rx, ry) = (x.load(rec)?, y.load(rec)?);
    let a = int32_input(rec, rx)?;
    let b = int32_input(rec, ry)?;
    let ir = match op {
        JS_OP_BITAND => Some(IrOp::BAND),
        JS_OP_BITOR => Some(IrOp::BOR),
        JS_OP_BITXOR => Some(IrOp::BXOR),
        _ => None,
    };
    if let Some(ir) = ir {
        let r = rec.emit(ir, IrType::I64, a.0, b.0)?;
        return int32_result(rec, r);
    }
    let mask = rec.ki64(31)?;
    let count = rec.emit(IrOp::BAND, IrType::I64, b.0, mask.0)?;
    match op {
        JS_OP_SHL => {
            let r = rec.emit(IrOp::BSHL, IrType::I64, a.0, count.0)?;
            int32_result(rec, r)
        }
        JS_OP_SHR => {
            let low = conv(rec, a, IrType::I64, IrType::I32)?;
            let signed = conv(rec, low, IrType::I32, IrType::I64)?;
            let r = rec.emit(IrOp::BSAR, IrType::I64, signed.0, count.0)?;
            i64_to_int(rec, r)
        }
        _ => {
            let low = conv(rec, a, IrType::I64, IrType::U32)?;
            let unsigned = conv(rec, low, IrType::U32, IrType::I64)?;
            let r = rec.emit(IrOp::BSHR, IrType::I64, unsigned.0, count.0)?;
            i64_to_int(rec, r)
        }
    }
}

// ── comparisons ─────────────────────────────────────────────────────────────────────

/// True for `!==` and `!=`.
const fn negated(op: u32) -> bool {
    matches!(op, JS_OP_SNE | JS_OP_ANE)
}

/// The numeric comparison of a `JS_OP_*` comparison.
const fn cmp_op(op: u32) -> CmpOp {
    match op {
        JS_OP_SNE | JS_OP_ANE => CmpOp::Ne,
        JS_OP_LT => CmpOp::Lt,
        JS_OP_LE => CmpOp::Le,
        JS_OP_GT => CmpOp::Gt,
        JS_OP_GE => CmpOp::Ge,
        _ => CmpOp::Eq,
    }
}

/// The type guard of an operand of `JavaScript` type `t`: its typed ref, or `None` when the
/// trace cannot type it so.
fn guard_type(rec: &mut Recorder, operand: Operand, t: JsType) -> RecResult<Option<IrRef>> {
    if let Some(value) = operand.constant {
        return rec.constant(value).map(Some);
    }
    if t == JsType::Undefined {
        let r = rec.get_val(operand.slot)?;
        let undefined = rec.kval(Value::UNDEFINED)?;
        rec.guard(IrOp::EQ, r, undefined)?;
        return Ok(Some(r));
    }
    let r = rec.get(operand.slot)?;
    let typed = match t {
        JsType::Number => matches!(rec.ty(r), IrType::INT | IrType::FLT),
        JsType::String => rec.ty(r) == IrType::STR,
        JsType::Boolean => matches!(rec.ty(r), IrType::TRUE | IrType::FALSE),
        JsType::Null => rec.ty(r) == IrType::NONE,
        JsType::Object => matches!(
            rec.ty(r),
            IrType::DICT | IrType::LIST | IrType::TUPLE | IrType::FUNC | IrType::OBJ
        ),
        JsType::Undefined => false,
    };
    Ok(typed.then_some(r))
}

/// Prepares the comparison `op` (`JS_OP_SEQ..=JS_OP_GE`) of `x` and `y` for
/// [`guard_compare`]: numbers as `Numeric`, equal strs or objects as `Identity` (`x == y`
/// exactly when the operands are equal), an outcome the guarded types decide as `Known`
/// (holding the comparison's result). `None` for the coercions left to the runtime.
fn compare(rec: &mut Recorder, op: u32, x: Operand, y: Operand) -> RecResult<Option<Scratch>> {
    if x.wide(rec) || y.wide(rec) {
        return Ok(None);
    }
    let (vx, vy) = (x.value(rec), y.value(rec));
    if number(vx) && number(vy) {
        let (rx, ry) = (x.load(rec)?, y.load(rec)?);
        let (rx, ry, flt) = arith::unify(rec, rx, ry)?;
        return Ok(Some(Scratch {
            x: rx,
            y: ry,
            mode: Mode::Numeric { flt },
        }));
    }
    if !matches!(op, JS_OP_SEQ | JS_OP_SNE | JS_OP_AEQ | JS_OP_ANE) {
        return Ok(None);
    }
    let (Some(tx), Some(ty)) = (JsType::of(vx), JsType::of(vy)) else {
        return Ok(None);
    };
    let strict = matches!(op, JS_OP_SEQ | JS_OP_SNE);
    let known = |equal: bool| Scratch {
        x: IrRef::NONE_OPERAND,
        y: IrRef::NONE_OPERAND,
        mode: Mode::Known(equal != negated(op)),
    };
    if tx != ty && !strict && !(tx.nullish() || ty.nullish()) {
        // `1 == "1"`, `true == 1`, `obj == "x"`: conversions.
        return Ok(None);
    }
    let (Some(rx), Some(ry)) = (guard_type(rec, x, tx)?, guard_type(rec, y, ty)?) else {
        return Ok(None);
    };
    if tx != ty {
        // Different types are never strictly equal; loosely, only `null == undefined`.
        return Ok(Some(known(!strict && tx.nullish() && ty.nullish())));
    }
    Ok(Some(match tx {
        JsType::Undefined | JsType::Null => known(true),
        JsType::Boolean => known(vx == vy),
        JsType::String => {
            let [outcome, equal, _] = access::str_equal(rec, (rx, vx), (ry, vy))?;
            Scratch {
                x: outcome,
                y: equal,
                mode: Mode::Identity,
            }
        }
        JsType::Object => Scratch {
            x: rec.boxed(rx)?,
            y: rec.boxed(ry)?,
            mode: Mode::Identity,
        },
        JsType::Number => return Ok(None),
    }))
}

/// Guards that the comparison `op` prepared by [`compare`] has outcome `holds`.
fn guard_compare(rec: &mut Recorder, op: u32, holds: bool) -> RecResult<()> {
    let Scratch { x, y, mode } = rec.scratch;
    match mode {
        Mode::Known(known) if known == holds => Ok(()),
        Mode::Known(_) => Err(Abort("comparison outcome mismatch")),
        Mode::Numeric { flt } => rec.guard(arith::compare_guard(cmp_op(op), flt, holds), x, y),
        Mode::Identity => {
            let equal = holds != negated(op);
            rec.guard(if equal { IrOp::EQ } else { IrOp::NE }, x, y)
        }
        _ => Err(Abort("comparison without operands")),
    }
}

// ── truth ───────────────────────────────────────────────────────────────────────────

/// The `JavaScript` truth test of slot `slot`, or `None` when the runtime decides it.
fn truth(rec: &mut Recorder, slot: usize) -> RecResult<Option<Scratch>> {
    let value = rec.value(slot);
    let none = IrRef::NONE_OPERAND;
    let known = |truthy: bool| Scratch {
        x: none,
        y: none,
        mode: Mode::Known(truthy),
    };
    if value.is_undefined() {
        let r = rec.get_val(slot)?;
        let undefined = rec.kval(Value::UNDEFINED)?;
        rec.guard(IrOp::EQ, r, undefined)?;
        return Ok(Some(known(false)));
    }
    if value.kind() == Kind::Special || rec.holds_wide(slot) {
        return Ok(None);
    }
    let r = rec.get(slot)?;
    let (x, y) = match rec.ty(r) {
        IrType::TRUE => return Ok(Some(known(true))),
        IrType::FALSE | IrType::NONE => return Ok(Some(known(false))),
        // Every object is true, an empty array or object included; a big int is nonzero.
        IrType::DICT | IrType::LIST | IrType::TUPLE | IrType::FUNC | IrType::OBJ | IrType::BIGINT => {
            return Ok(Some(known(true)));
        }
        IrType::INT => (r, rec.kint(0)?),
        IrType::FLT => {
            return Ok(Some(Scratch {
                x: r,
                y: rec.kflt(0.0)?,
                mode: Mode::FloatTruth(value.as_f64().to_bits()),
            }));
        }
        IrType::BOOL => {
            let int = conv(rec, r, IrType::BOOL, IrType::INT)?;
            (int, rec.kint(0)?)
        }
        IrType::STR => {
            if let Some(text) = join::known_text(rec, r) {
                return Ok(Some(known(string::len(text) != 0)));
            }
            let text = join::contents(rec, r);
            let len = rec.emit(IrOp::FLOAD, IrType::I64, text.0, Field::StrLength as u16)?;
            (len, rec.ki64(0)?)
        }
        _ => return Ok(None),
    };
    Ok(Some(Scratch {
        x,
        y,
        mode: Mode::Test,
    }))
}

/// Guards that the operand prepared by [`truth`] has truth `truthy`.
fn guard_truth(rec: &mut Recorder, truthy: bool) -> RecResult<()> {
    let Scratch { x, y, mode } = rec.scratch;
    match mode {
        Mode::Known(known) if known == truthy => Ok(()),
        Mode::Known(_) => Err(Abort("branch outcome mismatch")),
        Mode::Test => rec.guard(if truthy { IrOp::NE } else { IrOp::EQ }, x, y),
        Mode::FloatTruth(bits) => {
            let f = f64::from_bits(bits);
            if truthy {
                // `x == x` fails on `NaN`, which `x != 0.0` lets through.
                rec.guard(IrOp::EQ, x, x)?;
                rec.guard(IrOp::NE, x, y)
            } else if f.is_nan() {
                rec.guard(IrOp::NE, x, x)
            } else if f == 0.0 {
                rec.guard(IrOp::EQ, x, y)
            } else {
                Err(Abort("branch outcome mismatch"))
            }
        }
        _ => Err(Abort("truth test without an operand")),
    }
}

// ── unary operators ─────────────────────────────────────────────────────────────────

/// `JS_UNARY`: `R[A] = op R[B]`, the operator in C.
fn unary(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let value = rec.value(insn.b);
    if rec.holds_wide(insn.b) {
        return generic::callg(rec, insn);
    }
    let op = flags(insn.c);
    let r = match op {
        JS_UNARY_POS if number(value) => rec.get(insn.b)?,
        JS_UNARY_NEG if value.is_float() => {
            let x = rec.get(insn.b)?;
            rec.emit(IrOp::NEG, IrType::FLT, x.0, 0)?
        }
        JS_UNARY_NEG if value.is_int() => {
            let x = rec.get(insn.b)?;
            let zero = rec.kint(0)?;
            let a = value.as_int();
            if a == 0 {
                // `-0` is a float.
                rec.guard(IrOp::EQ, x, zero)?;
                rec.kflt(-0.0)?
            } else if Value::int(-a).is_none() {
                let f = arith::to_flt(rec, x)?;
                rec.emit(IrOp::NEG, IrType::FLT, f.0, 0)?
            } else {
                rec.guard(IrOp::NE, x, zero)?;
                rec.emit(IrOp::NEG, IrType::INT.guarded(), x.0, 0)?
            }
        }
        JS_UNARY_BITNOT if number(value) => {
            let x = rec.get(insn.b)?;
            let wide = int32_input(rec, x)?;
            let inverted = rec.emit(IrOp::BNOT, IrType::I64, wide.0, 0)?;
            int32_result(rec, inverted)?
        }
        JS_UNARY_NOT | JS_UNARY_BOOL => {
            let Some(scratch) = truth(rec, insn.b)? else {
                return generic::callg(rec, insn);
            };
            rec.scratch = scratch;
            rec.pending = Pending::Js;
            return Ok(());
        }
        JS_UNARY_TYPEOF => {
            if !guard_typeof(rec, insn.b, value)? {
                return generic::callg(rec, insn);
            }
            rec.pending = Pending::Js;
            return Ok(());
        }
        JS_UNARY_TOSTRING if exact_str(value) => rec.get(insn.b)?,
        JS_UNARY_TOSTRING => {
            let Some(t) = JsType::of(value).filter(|&t| t != JsType::Object && t != JsType::String)
            else {
                return generic::callg(rec, insn);
            };
            let Some(x) = guard_type(rec, Operand::reg(insn.b), t)? else {
                return generic::callg(rec, insn);
            };
            let boxed = rec.boxed(x)?;
            let text = helpers::call(rec, helpers::JS_TO_STRING, &[boxed])?;
            rec.emit(IrOp::UNBOX, IrType::STR.guarded(), text.0, 0)?
        }
        _ => return generic::callg(rec, insn),
    };
    rec.set(insn.a, r);
    Ok(())
}

/// Guards the type of slot `slot` (holding `value`) so that it fixes `typeof`: numbers,
/// strs, bools, `null`, `undefined`, exact functions and exact containers. False (nothing
/// guarded that matters) for other objects, whose `typeof` the runtime decides.
fn guard_typeof(rec: &mut Recorder, slot: usize, value: Value) -> RecResult<bool> {
    let t = match value.kind() {
        Kind::Func | Kind::Dict | Kind::List | Kind::Tuple => JsType::Object,
        Kind::Obj => return Ok(false),
        _ => match JsType::of(value) {
            Some(t) => t,
            None => return Ok(false),
        },
    };
    Ok(guard_type(rec, Operand::reg(slot), t)?.is_some())
}

// ── properties and elements ─────────────────────────────────────────────────────────

/// Pass values from the current (possibly inlined) frame's slot map, never the interpreter
/// register window: recursive calls may have returned values that exist only in SSA.
fn build_object(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if insn.c > helpers::JS_LITERAL_WINDOW || vm::tracemalloc::is_tracing() {
        return generic::callg(rec, insn);
    }
    let template = *rec
        .code()
        .consts()
        .get(insn.x as usize)
        .ok_or(Abort("literal template out of range"))?;
    if !access::runtime(rec).is_exact(template, objects::BuiltinType::FrozenDict)
        || !dict::frozen_storage(template).is_some_and(|table| dict::len(table) == insn.c)
    {
        return Err(Abort("invalid literal template"));
    }
    helpers::guard_unobserved_allocs(rec)?;
    let template = rec.kobj(template)?;
    let mut args = [rec.kval(Value::NONE)?; 1 + helpers::JS_LITERAL_WINDOW];
    args[0] = rec.boxed(template)?;
    for (index, arg) in args[1..].iter_mut().take(insn.c).enumerate() {
        let value = access::value_ref(rec, insn.b + index)?;
        *arg = rec.boxed(value)?;
    }
    let mapping = helpers::call(rec, helpers::JS_BUILD_OBJECT, &args)?;
    // MISSING on allocation failure: exit before the literal so the interpreter raises.
    let dict = rec.emit(IrOp::UNBOX, IrType::DICT.guarded(), mapping.0, 0)?;
    rec.set(insn.a, dict);
    Ok(())
}

/// The attribute name of `insn` (an `I_ATTR` operand in C), when it is an exact `str`.
fn attr_name(rec: &Recorder, insn: &Insn) -> Option<(Value, Gc<Str>)> {
    let name = rec.code().attr_sites().get(insn.c).map(|site| site.name)?;
    Gc::<Str>::exact(name).map(|text| (name, text))
}

/// True for the name `length`.
fn is_length(name: Gc<Str>) -> bool {
    string::narrow_units(&name) == Some(b"length".as_slice())
}

/// Whether `object` resolves `JS_GET_PROP`/`JS_SET_PROP` through Python's attribute protocol
/// (`attribute::getattr_opt` / `attribute::setattr`) rather than JS dict/array/str/primitive
/// or generator-prototype special cases.
fn js_uses_py_attr(object: Value) -> bool {
    object.is_heap()
        && !object.is_str()
        && !object.is_bigint()
        && Gc::<Dict>::downcast(object).is_none()
        && Gc::<List>::exact(object).is_none()
        && AnyGen::downcast(object).is_none()
}

/// Whether `object` is a JS callable (matches `js_runtime::is_callable`) that is not a class,
/// in which case `JS_LOAD_METHOD` consults `Function.prototype` before Python attributes.
fn js_checks_function_proto(rec: &Recorder, object: Value) -> bool {
    if Gc::<Type>::downcast(object).is_some() {
        return false;
    }
    object.is_func()
        || objects::descr::native_def(object).is_some()
        || Gc::<objects::descr::BoundMethod>::downcast(object).is_some()
        || access::runtime(rec).type_of(object).slot(Slot::Call).is_some()
}

/// `JS_GET_PROP`: `R[A] = R[B].name`.
fn get_prop(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let object = rec.value(insn.b);
    let Some((name, text)) = attr_name(rec, insn) else {
        return generic::callg(rec, insn);
    };
    if let Some(map) = Gc::<Dict>::exact(object) {
        if dict::get_str(map, text).is_none() {
            // The prototype chain or `undefined`.
            return generic::callg(rec, insn);
        }
        let value = access::dict_own_get(rec, insn.b, map, name, None)?;
        rec.set(insn.a, value);
        return Ok(());
    }
    if Gc::<List>::exact(object).is_some() {
        if !is_length(text) {
            return generic::callg(rec, insn);
        }
        let items = rec.get(insn.b)?;
        let len = rec.emit(IrOp::FLOAD, IrType::I64, items.0, Field::ListLen as u16)?;
        let len = i64_to_int(rec, len)?;
        rec.set(insn.a, len);
        return Ok(());
    }
    if let Some(source) = Gc::<Str>::exact(object) {
        if !is_length(text) || string::unit_width(source) > 2 {
            return generic::callg(rec, insn);
        }
        let r = rec.get(insn.b)?;
        let len = if let Some(known) = join::known_text(rec, r) {
            let units = i64::try_from(string::utf16_len(known)).map_err(|_| Abort("str too long"))?;
            rec.kint(units)?
        } else {
            // Without astral characters (width 1 or 2), `UTF-16` units are code points.
            let text = join::contents(rec, r);
            let state = rec.emit(IrOp::FLOAD, IrType::U32, text.0, Field::StrState as u16)?;
            let state = conv(rec, state, IrType::U32, IrType::I64)?;
            let mask = rec.ki64(7)?;
            let width = rec.emit(IrOp::BAND, IrType::I64, state.0, mask.0)?;
            let two = rec.ki64(2)?;
            rec.guard(IrOp::LE, width, two)?;
            let len = rec.emit(IrOp::FLOAD, IrType::I64, text.0, Field::StrLength as u16)?;
            i64_to_int(rec, len)?
        };
        rec.set(insn.a, len);
        return Ok(());
    }
    if js_uses_py_attr(object) && access::js_load_attr(rec, insn, object)? {
        return Ok(());
    }
    generic::callg(rec, insn)
}

/// `JS_SET_PROP`: `R[B].name = R[A]`.
fn set_prop(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let object = rec.value(insn.b);
    if let Some(map) = Gc::<Dict>::exact(object)
        && let Some((name, _)) = attr_name(rec, insn)
    {
        return access::dict_own_set(rec, insn, insn.b, map, name, None);
    }
    if js_uses_py_attr(object) && access::js_store_attr(rec, insn, object)? {
        return Ok(());
    }
    generic::callg(rec, insn)
}

/// `JS_LOAD_METHOD`: `R[A] = R[B].name`, `R[A+2] = receiver | NO_SELF`.
fn load_method(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let object = rec.value(insn.b);
    let Some((name, text)) = attr_name(rec, insn) else {
        return generic::callg(rec, insn);
    };
    if let Some(map) = Gc::<Dict>::exact(object) {
        let Some(found) = dict::get_str(map, text) else {
            return generic::callg(rec, insn);
        };
        let Some(function) = Gc::<Function>::exact(found) else {
            return generic::callg(rec, insn);
        };
        let value = access::dict_own_get(rec, insn.b, map, name, None)?;
        let receiver = rec.get(insn.b)?;
        // The own property's exact function decides whether `this` is bound (`JS_THIS` or
        // `METHOD`) or `NO_SELF` (arrow / plain function). Guarding its identity fixes its
        // code flags and lets the following `CALL_METHOD` inline it without re-guarding.
        let expected = rec.kobj(found)?;
        let unboxed = rec.emit(IrOp::UNBOX, IrType::FUNC.guarded(), value.0, 0)?;
        rec.guard(IrOp::EQ, unboxed, expected)?;
        let code = function.code();
        let binds = code.has_flags(CodeFlags::JS_THIS) || code.has_flags(CodeFlags::METHOD);
        let staged_self = if binds {
            receiver
        } else {
            rec.kval(Value::NO_SELF)?
        };
        rec.set(insn.a, expected);
        rec.set(insn.a + 2, staged_self);
        return Ok(());
    }
    if js_uses_py_attr(object)
        && !js_checks_function_proto(rec, object)
        && access::js_load_method(rec, insn, object)?
    {
        return Ok(());
    }
    generic::callg(rec, insn)
}

/// `JS_GET_ELEM`: `R[A] = R[B][R[C]]`.
fn get_elem(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let object = rec.value(insn.b);
    let key = rec.value(insn.c);
    if rec.holds_wide(insn.c) {
        return generic::callg(rec, insn);
    }
    if let Some(items) = Gc::<List>::exact(object)
        && key.is_int()
        && let Ok(index) = usize::try_from(key.as_int())
    {
        if index < list::len(items) {
            // In range and not negative: `R[B][R[C]]` as Python indexes it.
            return access::get_item(rec, insn);
        }
        let receiver = rec.get(insn.b)?;
        let k = rec.get(insn.c)?;
        let k = conv(rec, k, IrType::INT, IrType::I64)?;
        let len = rec.emit(IrOp::FLOAD, IrType::I64, receiver.0, Field::ListLen as u16)?;
        rec.guard(IrOp::GE, k, len)?;
        let undefined = rec.kval(Value::UNDEFINED)?;
        rec.set(insn.a, undefined);
        return Ok(());
    }
    if let Some(map) = Gc::<Dict>::exact(object)
        && let Some(text) = Gc::<Str>::exact(key)
        && dict::get_str(map, text).is_some()
    {
        let value = access::dict_own_get(rec, insn.b, map, key, Some(insn.c))?;
        rec.set(insn.a, value);
        return Ok(());
    }
    generic::callg(rec, insn)
}

/// `JS_SET_ELEM`: `R[B][R[C]] = R[A]`.
fn set_elem(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let object = rec.value(insn.b);
    let key = rec.value(insn.c);
    if rec.holds_wide(insn.c) {
        return generic::callg(rec, insn);
    }
    if let Some(items) = Gc::<List>::exact(object)
        && key.is_int()
        && usize::try_from(key.as_int()).is_ok_and(|index| index < list::len(items))
    {
        return access::set_item(rec, insn);
    }
    if let Some(map) = Gc::<Dict>::exact(object)
        && exact_str(key)
    {
        return access::dict_own_set(rec, insn, insn.b, map, key, Some(insn.c));
    }
    generic::callg(rec, insn)
}
