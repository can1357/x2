//! Recording arithmetic, unary operators and value-producing comparisons
//! (`docs/contracts/jit-ir.md` §3.5 "arithmetic", "unary", "compares").
//!
//! Operands are read in `before`: `int`, `float` and `bool` values are loaded typed (a bool is
//! the constant of its value); anything else runs through `CALLG`. `after` reads the result
//! the interpreter produced and emits the operation specialised to it:
//!
//! - `int` × `int`: `ADDOV SUBOV MULOV` (overflow exits), `FLOORDIV MOD` (zero divisor and
//!   overflow exit), `PSHL PSAR` (negative count and overflow exit), `BAND BOR BXOR`; true
//!   division converts both to `flt`. When the result left the immediate range (a big int),
//!   the instruction runs through `CALLG`.
//! - `float` or mixed: `CONV int→flt`, then `ADD SUB MUL`, `/` as `NE b, 0.0` + `DIV`, `//` and
//!   `%` as the guard plus the `FLT_FLOORDIV`/`FLT_MOD` helpers, `**` through `FLT_POW` and an
//!   unbox of its result (a complex result exits).
//! - Constant operands give a constant result. `@`, `int ** int` and anything else go through
//!   `CALLG`.
//! - `list + list` of exact lists: the `list_concat` helper.
//! - `str + str` of exact strs: both guarded `str`, then the `str_concat` helper; `str % args`
//!   that needs no Python ([`helpers::percent_leaf`]): a constant `str_plan` or `str_mod`.
//! - Unary: `int` `NEG` (guarded) and `BNOT`, `flt` `NEG`, `+x` is `x`.
//! - Comparisons on numbers guard the observed outcome and produce the constant `True` or
//!   `False`; `is`/`is not` compare the boxed operands.

use abi::{CmpOp, Kind, Op, Value};
use objects::BuiltinType;
use objects::Gc;
use objects::compare::RichOp;
use objects::halfpow;
use objects::number::OperatorForm;
use objects::string::Str;
use vm::dunder::Operator;

use crate::helpers;
use crate::ir::ops::{FPM_SQRT, conv_mode};
use crate::ir::{IrOp, IrRef, IrType};
use crate::record::calls::{self, OperandRef};
use crate::record::{Abort, Insn, Mode, Pending, RecResult, Recorder, Scratch, access, generic};

/// The binary operators by the low nibble of their opcode byte.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BinOp {
    Add,
    Sub,
    Mul,
    MatMul,
    TrueDiv,
    FloorDiv,
    Mod,
    Pow,
    LShift,
    RShift,
    And,
    Xor,
    Or,
}

const BINOPS: [BinOp; 13] = [
    BinOp::Add,
    BinOp::Sub,
    BinOp::Mul,
    BinOp::MatMul,
    BinOp::TrueDiv,
    BinOp::FloorDiv,
    BinOp::Mod,
    BinOp::Pow,
    BinOp::LShift,
    BinOp::RShift,
    BinOp::And,
    BinOp::Xor,
    BinOp::Or,
];

impl BinOp {
    /// The runtime's operator of the same name.
    const fn number(self) -> objects::BinOp {
        match self {
            Self::Add => objects::BinOp::Add,
            Self::Sub => objects::BinOp::Sub,
            Self::Mul => objects::BinOp::Mul,
            Self::MatMul => objects::BinOp::MatMul,
            Self::TrueDiv => objects::BinOp::TrueDiv,
            Self::FloorDiv => objects::BinOp::FloorDiv,
            Self::Mod => objects::BinOp::Mod,
            Self::Pow => objects::BinOp::Pow,
            Self::LShift => objects::BinOp::LShift,
            Self::RShift => objects::BinOp::RShift,
            Self::And => objects::BinOp::And,
            Self::Xor => objects::BinOp::Xor,
            Self::Or => objects::BinOp::Or,
        }
    }
}

/// The form of an arithmetic opcode: in place (`I…` opcodes, bytes `0xa0..=0xbc`) or binary.
const fn form(op: Op) -> OperatorForm {
    if (op as u8) >= 0xa0 {
        OperatorForm::InPlace
    } else {
        OperatorForm::Binary
    }
}

/// The rich comparison of a value-producing comparison opcode.
const fn rich_op(op: Op) -> Option<RichOp> {
    match op {
        Op::CMP_EQ => Some(RichOp::Eq),
        Op::CMP_NE => Some(RichOp::Ne),
        Op::CMP_LT => Some(RichOp::Lt),
        Op::CMP_LE => Some(RichOp::Le),
        Op::CMP_GT => Some(RichOp::Gt),
        Op::CMP_GE => Some(RichOp::Ge),
        _ => None,
    }
}

/// Records `insn` as its Python special method inlined as the interpreter's `CONT_OPERATOR`
/// frame (`calls::binary_dunder`) when an operand is an instance whose class defines it; the
/// operands are (constant, slot) pairs. False when the operator runs natively.
fn dunder(
    rec: &mut Recorder,
    insn: &Insn,
    x: (Option<Value>, usize),
    y: (Option<Value>, usize),
    operator: Operator,
) -> RecResult<bool> {
    let instance = |value: Value| value.kind() == Kind::Obj;
    let vx = x.0.unwrap_or_else(|| rec.value(x.1));
    let vy = y.0.unwrap_or_else(|| rec.value(y.1));
    if !instance(vx) && !instance(vy) {
        return Ok(false);
    }
    let a = OperandRef {
        value: vx,
        r: operand(rec, x.0, x.1)?,
    };
    let b = OperandRef {
        value: vy,
        r: operand(rec, y.0, y.1)?,
    };
    calls::binary_dunder(rec, insn, a, b, operator)
}

/// The operator of a Python arithmetic opcode (bytes `0x70..=0xbc` whose low nibble is at most
/// `0x0c`; the `JavaScript` opcodes in the gaps have none).
fn binop(op: Op) -> Option<BinOp> {
    let byte = op as u8;
    if !super::is_arith_byte(byte) {
        return None;
    }
    BINOPS.get(usize::from(byte & 0x0f)).copied()
}

/// True when the opcode's first operand is the constant (`KV` forms).
const fn constant_first(op: Op) -> bool {
    (op as u8) & 0xf0 == 0x90
}

/// True when the opcode's second operand is a constant (`VK` forms, plain and in place).
const fn constant_second(op: Op) -> bool {
    matches!((op as u8) & 0xf0, 0x80 | 0xb0)
}

/// True for the values numeric operations record inline: `int`, `float`, `bool`.
pub(super) const fn numeric(value: Value) -> bool {
    value.is_int() || value.is_float() || value.is_bool()
}

/// `r` as an `int`: itself, the constant of a bool constant, or `CONV bool→int`.
pub(super) fn to_int(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    match rec.ty(r) {
        IrType::INT => Ok(r),
        IrType::TRUE => rec.kint(1),
        IrType::FALSE => rec.kint(0),
        IrType::BOOL => rec.emit(
            IrOp::CONV,
            IrType::INT,
            r.0,
            conv_mode(IrType::BOOL, IrType::INT),
        ),
        _ => Err(Abort("not a number")),
    }
}

/// `r` as a `flt`: itself, or `CONV int→flt` of its `int` form.
pub(super) fn to_flt(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    if rec.ty(r) == IrType::FLT {
        return Ok(r);
    }
    let int = to_int(rec, r)?;
    rec.emit(
        IrOp::CONV,
        IrType::FLT,
        int.0,
        conv_mode(IrType::INT, IrType::FLT),
    )
}

/// Converts the numeric operands `x`, `y` to a common type: both `flt` when either is one,
/// else both `int`. Returns them and whether they are `flt`.
pub(super) fn unify(rec: &mut Recorder, x: IrRef, y: IrRef) -> RecResult<(IrRef, IrRef, bool)> {
    if rec.ty(x) == IrType::FLT || rec.ty(y) == IrType::FLT {
        Ok((to_flt(rec, x)?, to_flt(rec, y)?, true))
    } else {
        Ok((to_int(rec, x)?, to_int(rec, y)?, false))
    }
}

/// The IR guard that holds when the ordering comparison `op` on the operands is `holds`:
/// the compare itself, or its negation (`^ 1` on ints, `^ 5` on floats, where the negation
/// of an ordered compare is the unordered one; `EQ`/`NE` swap on both).
pub(super) fn compare_guard(op: CmpOp, flt: bool, holds: bool) -> IrOp {
    let base = match op {
        CmpOp::Lt => IrOp::LT,
        CmpOp::Le => IrOp::LE,
        CmpOp::Gt => IrOp::GT,
        CmpOp::Ge => IrOp::GE,
        CmpOp::Ne => IrOp::NE,
        _ => IrOp::EQ,
    };
    if holds {
        return base;
    }
    let flip = if flt && !matches!(base, IrOp::EQ | IrOp::NE) {
        5
    } else {
        1
    };
    IrOp::from_u8(base as u8 ^ flip).unwrap_or(base)
}

/// The comparison of a `CMP_*` opcode.
const fn cmp_op(op: Op) -> CmpOp {
    match op {
        Op::CMP_NE => CmpOp::Ne,
        Op::CMP_LT => CmpOp::Lt,
        Op::CMP_LE => CmpOp::Le,
        Op::CMP_GT => CmpOp::Gt,
        Op::CMP_GE => CmpOp::Ge,
        Op::CMP_IS => CmpOp::Is,
        Op::CMP_IS_NOT => CmpOp::IsNot,
        _ => CmpOp::Eq,
    }
}

/// Reads a typed numeric operand: the constant of a `K` operand or the typed slot.
fn operand(rec: &mut Recorder, constant: Option<Value>, slot: usize) -> RecResult<IrRef> {
    match constant {
        // A big-int constant within 64 bits is a wide int (jit-ir.md §2.1).
        Some(value) if value.is_bigint() && access::wide_loadable(value) => {
            rec.ki64(objects::int::to_i64(value).unwrap_or_default())
        }
        Some(value) => rec.constant(value),
        // A wide int stays `i64` (the lowering widens or narrows it).
        None if rec.holds_wide(slot) => rec.get_val(slot),
        None => rec.get(slot),
    }
}

/// An `==` / `!=` that the identity fallback settles (`objects::compare::identity_equality`).
pub(super) enum IdentityEquality {
    /// The guarded types fix the result: an operand is not an object, so identity is known.
    Known(bool),
    /// Two objects: `Identity` (`Distinct` for `!=`) of the boxed operands.
    Compare(Scratch),
}

/// Guards the types that settle a rich comparison by identity. The guards exit at the
/// comparison, not its untaken successor: a different type may have to run Python.
pub(super) fn guard_identity_equality(
    rec: &mut Recorder,
    op: RichOp,
    x: usize,
    y: usize,
    constant: Option<Value>,
) -> RecResult<Option<IdentityEquality>> {
    let a = rec.value(x);
    let b = constant.unwrap_or_else(|| rec.value(y));
    let rt = access::runtime(rec);
    let Some(holds) = objects::compare::identity_equality(rt, a, b, op) else {
        return Ok(None);
    };
    let versions = [a, b].map(|value| value.is_obj().then(|| rt.type_of(value).version.get()));
    if versions.contains(&Some(0)) {
        return Ok(None);
    }
    let mut objects = [IrRef::NONE_OPERAND; 2];
    let operands = [(a, Some(x)), (b, constant.is_none().then_some(y))];
    for (i, (value, slot)) in operands.into_iter().enumerate() {
        if let Some(version) = versions[i] {
            objects[i] = match slot {
                Some(slot) => rec.get(slot)?,
                None => rec.constant(value)?,
            };
            access::guard_type_version(rec, objects[i], version)?;
        } else if let Some(slot) = slot
            && !rec.holds_wide(slot)
        {
            // The guarded tag fixes an exact builtin; an unboxed wide int is already known.
            objects[i] = rec.get(slot)?;
        } else if slot.is_none() {
            objects[i] = rec.constant(value)?;
        }
    }
    // Two heap objects (functions, classes, modules: tagged kinds without a type version)
    // are equal exactly when identical: their identity is compared at run time. With an
    // immediate operand the guarded tags alone decide.
    if versions.contains(&None) && !(a.is_heap() && b.is_heap()) {
        return Ok(Some(IdentityEquality::Known(holds)));
    }
    let [x, y] = objects;
    Ok(Some(IdentityEquality::Compare(Scratch {
        x: rec.boxed(x)?,
        y: rec.boxed(y)?,
        mode: if op == RichOp::Ne {
            Mode::Distinct
        } else {
            Mode::Identity
        },
    })))
}

/// Records the operands of an arithmetic, unary or comparison instruction.
pub(super) fn before(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    match insn.op {
        Op::POS | Op::NEG | Op::INVERT => {
            let value = rec.value(insn.d as usize);
            if !value.is_int() && access::runtime(rec).is_exact(value, BuiltinType::Int) {
                // A big int: read untyped, through the big-int lowering after.
                let x = rec.get_val(insn.d as usize)?;
                rec.scratch = Scratch {
                    x,
                    y: IrRef::NONE_OPERAND,
                    mode: Mode::BigInt,
                };
                rec.pending = Pending::Arith;
                return Ok(());
            }
            if !numeric(value) {
                return generic::callg(rec, insn);
            }
            let x = rec.get(insn.d as usize)?;
            rec.scratch = Scratch {
                x,
                y: IrRef::NONE_OPERAND,
                mode: Mode::None,
            };
        }
        Op::CMP_IS | Op::CMP_IS_NOT => {
            let x = rec.get_val(insn.b)?;
            let y = rec.get_val(insn.c)?;
            let (x, y) = (rec.boxed(x)?, rec.boxed(y)?);
            rec.scratch = Scratch {
                x,
                y,
                mode: Mode::Identity,
            };
        }
        Op::CMP_EQ | Op::CMP_NE | Op::CMP_LT | Op::CMP_LE | Op::CMP_GT | Op::CMP_GE => {
            let (vx, vy) = (rec.value(insn.b), rec.value(insn.c));
            if let Some(rich) = rich_op(insn.op)
                && let Some(settled) = guard_identity_equality(rec, rich, insn.b, insn.c, None)?
            {
                match settled {
                    IdentityEquality::Known(holds) => {
                        rec.set(insn.a, crate::ir::IrBuf::kbool(holds));
                    }
                    IdentityEquality::Compare(scratch) => {
                        rec.scratch = scratch;
                        rec.pending = Pending::Arith;
                    }
                }
                return Ok(());
            }
            let rt = access::runtime(rec);
            if matches!(insn.op, Op::CMP_EQ | Op::CMP_NE)
                && objects::bytes::exact_type(rt, vx).is_some()
                && objects::bytes::exact_type(rt, vy).is_some()
            {
                let a = access::value_ref(rec, insn.b)?;
                let b = access::value_ref(rec, insn.c)?;
                rec.scratch = Scratch {
                    x: access::bytes_equal(rec, a, b)?,
                    y: rec.kval(Value::from_bool(insn.op == Op::CMP_EQ))?,
                    mode: Mode::Identity,
                };
                rec.pending = Pending::Arith;
                return Ok(());
            }
            if (rec.holds_wide(insn.b) || rec.holds_wide(insn.c))
                && (vx.is_int() || rec.holds_wide(insn.b))
                && (vy.is_int() || rec.holds_wide(insn.c))
            {
                // A wide int against an int: both as `i64`, the usual numeric guard.
                let x = operand(rec, None, insn.b)?;
                let y = operand(rec, None, insn.c)?;
                let x = access::widen(rec, x)?;
                let y = access::widen(rec, y)?;
                rec.scratch = Scratch {
                    x,
                    y,
                    mode: Mode::Numeric { flt: false },
                };
                rec.pending = Pending::Arith;
                return Ok(());
            }
            if let Some(rich) = rich_op(insn.op)
                && big_numbers(rec, vx, vy)
            {
                // A big int against a number: the `num_compare` helper's bool, guarded to the
                // outcome like an identity.
                let (x, y) = (rec.get_val(insn.b)?, rec.get_val(insn.c)?);
                let holds = access::num_compare(rec, x, y, rich)?;
                rec.scratch = Scratch {
                    x: holds,
                    y: rec.kval(Value::TRUE)?,
                    mode: Mode::Identity,
                };
                rec.pending = Pending::Arith;
                return Ok(());
            }
            if !(numeric(vx) && numeric(vy)) {
                if let Some(rich) = rich_op(insn.op)
                    && dunder(
                        rec,
                        insn,
                        (None, insn.b),
                        (None, insn.c),
                        Operator::Compare(rich),
                    )?
                {
                    return Ok(());
                }
                return generic::callg(rec, insn);
            }
            let (x, y) = (rec.get(insn.b)?, rec.get(insn.c)?);
            let (x, y, flt) = unify(rec, x, y)?;
            rec.scratch = Scratch {
                x,
                y,
                mode: Mode::Numeric { flt },
            };
        }
        op => {
            let Some(binary) = binop(op) else {
                return generic::callg(rec, insn);
            };
            let constant = rec.code().consts().get(insn.c).copied();
            let (cx, cy) = if constant_first(op) {
                (constant, None)
            } else if constant_second(op) {
                (None, constant)
            } else {
                (None, None)
            };
            let (sx, sy) = if constant_first(op) {
                (insn.c, insn.b)
            } else {
                (insn.b, insn.c)
            };
            let vx = cx.unwrap_or_else(|| rec.value(sx));
            let vy = cy.unwrap_or_else(|| rec.value(sy));
            let exact_str = |v: Value| Gc::<Str>::exact(v).is_some();
            if binary == BinOp::Add && exact_str(vx) && exact_str(vy) {
                // Both typed `str` (guarded; the right one inside `str_concat_at`), then the
                // concatenation.
                let x = operand(rec, cx, sx)?;
                let joined = access::str_concat_at(rec, insn, x, (cx, sx), (cy, sy))?;
                rec.set(insn.a, joined);
                return Ok(());
            }
            let rt = access::runtime(rec);
            if binary == BinOp::Add
                && objects::bytes::exact_type(rt, vx).is_some()
                && objects::bytes::exact_type(rt, vy).is_some()
            {
                let x = operand(rec, cx, sx)?;
                let y = operand(rec, cy, sy)?;
                let inplace = access::ki64(rec, i64::from(form(op) == OperatorForm::InPlace))?;
                let joined = helpers::call(rec, helpers::BYTES_ADD, &[x, y, inplace])?;
                let missing = access::kval(rec, Value::MISSING)?;
                rec.guard(IrOp::NE, joined, missing)?;
                rec.set(insn.a, joined);
                return Ok(());
            }
            let exact_list = |v: Value| Gc::<objects::list::List>::exact(v).is_some();
            if binary == BinOp::Add
                && form(op) != OperatorForm::InPlace
                && exact_list(vx)
                && exact_list(vy)
            {
                // A new list of both (`+=` extends in place: `CALLG`).
                let x = operand(rec, cx, sx)?;
                let y = operand(rec, cy, sy)?;
                let joined = helpers::call(rec, helpers::LIST_CONCAT, &[x, y])?;
                let joined = rec.emit(IrOp::UNBOX, IrType::LIST.guarded(), joined.0, 0)?;
                rec.set(insn.a, joined);
                return Ok(());
            }
            if binary == BinOp::Mod && helpers::percent_leaf(vx, vy) {
                let template = operand(rec, cx, sx)?;
                let args = match cy {
                    Some(value) => rec.constant(value)?,
                    None => rec.get_val(sy)?,
                };
                let formatted = access::percent(rec, template, args, vx, vy)?;
                rec.set(insn.a, formatted);
                return Ok(());
            }
            // Wide loads (WideInt, jit-ir.md §2.1): when both operands are ints within 64
            // bits, an operand that is an exact big int at record time is read as `i64`, so a
            // loop accumulating beyond 2**46 carries an `i64` `PHI` and boxes only at exits.
            // An immediate stays `int`: wide snapshot entries keep side traces from growing.
            let wide_operands = !matches!(binary, BinOp::TrueDiv | BinOp::MatMul | BinOp::Pow)
                && (access::wide_loadable(vx) || (cx.is_none() && rec.holds_wide(sx)))
                && (access::wide_loadable(vy) || (cy.is_none() && rec.holds_wide(sy)));
            if wide_operands {
                if cx.is_none() && !rec.holds_wide(sx) && vx.is_bigint() {
                    access::load_wide(rec, sx)?;
                }
                if cy.is_none() && !rec.holds_wide(sy) && vy.is_bigint() {
                    access::load_wide(rec, sy)?;
                }
            }
            // A big-int constant within 64 bits is a `KI64` (`operand`) beside another int.
            let wide_constant =
                |c: Option<Value>| wide_operands && c.is_some_and(|v: Value| v.is_bigint());
            let ints = !vx.is_float() && !vy.is_float();
            let rt = access::runtime(rec);
            // An operand held as a wide int (`i64`) is a number of the int kind whatever its
            // size: it reaches `binary` typed.
            let wide_x = (cx.is_none() && rec.holds_wide(sx)) || wide_constant(cx);
            let wide_y = (cy.is_none() && rec.holds_wide(sy)) || wide_constant(cy);
            let big = |v: Value| !v.is_int() && rt.is_exact(v, BuiltinType::Int);
            let integral = |v: Value| v.is_int() || v.is_bool() || big(v);
            let boxed_big = (big(vx) && !wide_x) || (big(vy) && !wide_y);
            if integral(vx) && integral(vy) && boxed_big && binary != BinOp::TrueDiv {
                // An exact int beyond the immediate range: the boxed operands, read untyped
                // (the helper checks their kinds), go to the big-int lowering once the result
                // is known.
                let x = match cx {
                    Some(value) => rec.constant(value)?,
                    None => rec.get_val(sx)?,
                };
                let y = match cy {
                    Some(value) => rec.constant(value)?,
                    None => rec.get_val(sy)?,
                };
                rec.scratch = Scratch {
                    x: rec.boxed(x)?,
                    y: rec.boxed(y)?,
                    mode: Mode::BigInt,
                };
                rec.pending = Pending::Arith;
                return Ok(());
            }
            if !((numeric(vx) || wide_x) && (numeric(vy) || wide_y)) {
                let operator = Operator::Binary(binary.number(), form(op));
                if dunder(rec, insn, (cx, sx), (cy, sy), operator)? {
                    return Ok(());
                }
                return generic::callg(rec, insn);
            }
            if binary == BinOp::MatMul || (binary == BinOp::Pow && ints) {
                return generic::callg(rec, insn);
            }
            let x = operand(rec, cx, sx)?;
            let mut y = operand(rec, cy, sy)?;
            if cy.is_none() && ints && matches!(binary, BinOp::FloorDiv | BinOp::Mod) {
                y = super::divisor::speculate(rec, insn, y, vy)?;
            }
            rec.scratch = Scratch {
                x,
                y,
                mode: if binary == BinOp::Pow && vx.is_float() {
                    Mode::Power(vx.as_f64().to_bits())
                } else {
                    Mode::None
                },
            };
        }
    }
    rec.pending = Pending::Arith;
    Ok(())
}

/// True when `x` and `y` are exact numbers (int, bool, float) and one is an exact int beyond
/// the immediate range.
pub(super) fn big_numbers(rec: &Recorder, x: Value, y: Value) -> bool {
    let rt = access::runtime(rec);
    let big = |v: Value| !v.is_int() && rt.is_exact(v, BuiltinType::Int);
    (numeric(x) || big(x)) && (numeric(y) || big(y)) && (big(x) || big(y))
}

/// Emits the operation the interpreter just ran, specialised to its result.
pub(super) fn after(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let result = rec.value(insn.a);
    let Scratch { x, y, mode } = rec.scratch;
    match insn.op {
        Op::CMP_IS
        | Op::CMP_IS_NOT
        | Op::CMP_EQ
        | Op::CMP_NE
        | Op::CMP_LT
        | Op::CMP_LE
        | Op::CMP_GT
        | Op::CMP_GE => {
            if !result.is_bool() {
                return rec.generic_after(insn);
            }
            let holds = result.as_bool();
            let op = cmp_op(insn.op);
            let guard = match mode {
                Mode::Identity | Mode::Distinct => {
                    if holds ^ (op == CmpOp::IsNot || mode == Mode::Distinct) {
                        IrOp::EQ
                    } else {
                        IrOp::NE
                    }
                }
                Mode::Numeric { flt } => compare_guard(op, flt, holds),
                _ => return Err(Abort("comparison without operands")),
            };
            rec.guard(guard, x, y)?;
            rec.set(insn.a, crate::ir::IrBuf::kbool(holds));
            Ok(())
        }
        Op::POS | Op::NEG | Op::INVERT if mode == Mode::BigInt => big_unary(rec, insn, x, result),
        Op::POS | Op::NEG | Op::INVERT => unary(rec, insn, x, result),
        _ if mode == Mode::BigInt => big_binary(rec, insn, x, y, result),
        _ => {
            let base = match mode {
                Mode::Power(bits) => Some(f64::from_bits(bits)),
                _ => None,
            };
            binary(rec, insn, x, y, base, result)
        }
    }
}

/// `+x`, `-x`, `~x` on a number whose result is `result`.
fn unary(rec: &mut Recorder, insn: &Insn, x: IrRef, result: Value) -> RecResult<()> {
    if x.is_const() {
        let k = rec.constant(result)?;
        rec.set(insn.a, k);
        return Ok(());
    }
    let value = if rec.ty(x) == IrType::FLT {
        if !result.is_float() {
            return rec.generic_after(insn);
        }
        match insn.op {
            Op::POS => x,
            Op::NEG => rec.emit(IrOp::NEG, IrType::FLT, x.0, 0)?,
            _ => return rec.generic_after(insn),
        }
    } else {
        if !result.is_int() {
            // `-x` of the smallest immediate int (or a bool operand's result) left the range.
            return big_unary(rec, insn, x, result);
        }
        let x = to_int(rec, x)?;
        match insn.op {
            Op::POS => x,
            Op::NEG => rec.emit(IrOp::NEG, IrType::INT.guarded(), x.0, 0)?,
            _ => rec.emit(IrOp::BNOT, IrType::INT, x.0, 0)?,
        }
    };
    rec.set(insn.a, value);
    Ok(())
}

/// A binary operator on numbers whose result is `result`; `base` is the `float` left operand
/// of a `**` as the recording met it.
fn binary(
    rec: &mut Recorder,
    insn: &Insn,
    x: IrRef,
    y: IrRef,
    base: Option<f64>,
    result: Value,
) -> RecResult<()> {
    let Some(op) = binop(insn.op) else {
        return rec.generic_after(insn);
    };
    if x.is_const() && y.is_const() {
        let k = rec.constant(result)?;
        rec.set(insn.a, k);
        return Ok(());
    }
    let flt_operands = rec.ty(x) == IrType::FLT || rec.ty(y) == IrType::FLT;
    if flt_operands && (rec.ty(x) == IrType::I64 || rec.ty(y) == IrType::I64) {
        // A wide int with a float: the interpreter's mixed arithmetic.
        return rec.generic_after(insn);
    }
    let value = if flt_operands || op == BinOp::TrueDiv {
        if !result.is_float() {
            return rec.generic_after(insn);
        }
        let (x, y) = (to_flt(rec, x)?, to_flt(rec, y)?);
        match op {
            BinOp::Add => rec.emit(IrOp::ADD, IrType::FLT, x.0, y.0)?,
            BinOp::Sub => rec.emit(IrOp::SUB, IrType::FLT, x.0, y.0)?,
            BinOp::Mul => rec.emit(IrOp::MUL, IrType::FLT, x.0, y.0)?,
            BinOp::TrueDiv => {
                nonzero(rec, y)?;
                rec.emit(IrOp::DIV, IrType::FLT, x.0, y.0)?
            }
            BinOp::FloorDiv => {
                nonzero(rec, y)?;
                helpers::call(rec, helpers::FLT_FLOORDIV, &[x, y])?
            }
            BinOp::Mod => {
                nonzero(rec, y)?;
                helpers::call(rec, helpers::FLT_MOD, &[x, y])?
            }
            BinOp::Pow => flt_pow(rec, x, y, base)?,
            _ => return rec.generic_after(insn),
        }
    } else {
        let wide = rec.ty(x) == IrType::I64 || rec.ty(y) == IrType::I64;
        if !result.is_int() || wide {
            // A wide operand, or a result beyond the immediate range: in 64 bits when it fits
            // (jit-ir.md §2.1), else boxed through the big-int lowering.
            if let Some(r) = access::wide_binary(rec, insn, x, y, result)? {
                rec.set(insn.a, r);
                return Ok(());
            }
            let (x, y) = (rec.boxed(x)?, rec.boxed(y)?);
            return big_binary(rec, insn, x, y, result);
        }
        let (x, y) = (to_int(rec, x)?, to_int(rec, y)?);
        let guarded = IrType::INT.guarded();
        match op {
            BinOp::Add => rec.emit(IrOp::ADDOV, guarded, x.0, y.0)?,
            BinOp::Sub => rec.emit(IrOp::SUBOV, guarded, x.0, y.0)?,
            BinOp::Mul => rec.emit(IrOp::MULOV, guarded, x.0, y.0)?,
            BinOp::FloorDiv => rec.emit(IrOp::FLOORDIV, guarded, x.0, y.0)?,
            BinOp::Mod => rec.emit(IrOp::MOD, guarded, x.0, y.0)?,
            BinOp::LShift | BinOp::RShift => {
                let count = rec.emit(
                    IrOp::CONV,
                    IrType::I64,
                    y.0,
                    conv_mode(IrType::INT, IrType::I64),
                )?;
                let ir = if op == BinOp::LShift {
                    IrOp::PSHL
                } else {
                    IrOp::PSAR
                };
                rec.emit(ir, guarded, x.0, count.0)?
            }
            BinOp::And => rec.emit(IrOp::BAND, IrType::INT, x.0, y.0)?,
            BinOp::Xor => rec.emit(IrOp::BXOR, IrType::INT, x.0, y.0)?,
            BinOp::Or => rec.emit(IrOp::BOR, IrType::INT, x.0, y.0)?,
            BinOp::MatMul | BinOp::TrueDiv | BinOp::Pow => return rec.generic_after(insn),
        }
    };
    rec.set(insn.a, value);
    Ok(())
}

/// A binary operator on ints whose operands or result `result` are beyond the immediate
/// range: the boxed operands `x` and `y` (`val`) through the big-int lowering
/// (`access::int_binary`, which emits its guards), its `val` result to A; a result that is no
/// exact int (true division, a float operand) through `CALLG`.
fn big_binary(rec: &mut Recorder, insn: &Insn, x: IrRef, y: IrRef, result: Value) -> RecResult<()> {
    if !access::runtime(rec).is_exact(result, BuiltinType::Int) {
        return rec.generic_after(insn);
    }
    let value = access::int_binary(rec, insn, x, y)?;
    rec.set(insn.a, value);
    Ok(())
}

/// `+x`, `-x`, `~x` on an int whose operand or result `result` is beyond the immediate range:
/// the big-int lowering (`access::int_unary`), its `val` result to A; a result that is no
/// exact int through `CALLG`.
fn big_unary(rec: &mut Recorder, insn: &Insn, x: IrRef, result: Value) -> RecResult<()> {
    if !access::runtime(rec).is_exact(result, BuiltinType::Int) {
        return rec.generic_after(insn);
    }
    let x = rec.boxed(x)?;
    let value = access::int_unary(rec, insn, x)?;
    rec.set(insn.a, value);
    Ok(())
}

/// The largest `|2 * exponent|` of a half-integer power computed inline ([`flt_pow`]): 24
/// to 40 float operations.
const INLINE_TWICE: i32 = 7;

/// [`halfpow::Ops`] that emits the operations into the trace.
struct TraceOps<'a>(&'a mut Recorder);

impl TraceOps<'_> {
    fn flt(&mut self, op: IrOp, a: IrRef, b: IrRef) -> RecResult<IrRef> {
        self.0.emit(op, IrType::FLT, a.0, b.0)
    }
}

impl halfpow::Ops for TraceOps<'_> {
    type Value = IrRef;
    type Error = Abort;

    fn constant(&mut self, value: f64) -> RecResult<IrRef> {
        self.0.kflt(value)
    }
    fn sqrt(&mut self, a: IrRef) -> RecResult<IrRef> {
        self.0.emit(IrOp::FPMATH, IrType::FLT, a.0, FPM_SQRT)
    }
    fn add(&mut self, a: IrRef, b: IrRef) -> RecResult<IrRef> {
        self.flt(IrOp::ADD, a, b)
    }
    fn sub(&mut self, a: IrRef, b: IrRef) -> RecResult<IrRef> {
        self.flt(IrOp::SUB, a, b)
    }
    fn mul(&mut self, a: IrRef, b: IrRef) -> RecResult<IrRef> {
        self.flt(IrOp::MUL, a, b)
    }
    fn div(&mut self, a: IrRef, b: IrRef) -> RecResult<IrRef> {
        self.flt(IrOp::DIV, a, b)
    }
    fn mul_error(&mut self, a: IrRef, b: IrRef) -> RecResult<IrRef> {
        self.flt(IrOp::MULERR, a, b)
    }
}

/// The half-integer power `x ** (n / 2)` as trace instructions, for `x` guarded inside
/// `halfpow::base_range(n)`: the fast path of `halfpow::half_power` (the same operations in
/// the same order, each correctly rounded, so the same value) under a guard that its two
/// candidates agree, which is the test `half_power` makes before it falls back to exact
/// integer arithmetic. `None` when the candidates differ for `now` (the base the recording
/// met: the guard would fail at once), the host has no fused multiply, or `n` is large.
fn inline_half_power(
    rec: &mut Recorder,
    x: IrRef,
    n: i32,
    now: Option<f64>,
) -> RecResult<Option<IrRef>> {
    let Some(now) = now else {
        return Ok(None);
    };
    if n.abs() > INLINE_TWICE || !crate::target::fused_multiply() {
        return Ok(None);
    }
    let Ok((more, less)) = halfpow::candidates(&mut halfpow::F64, now, n);
    if more.to_bits() != less.to_bits() {
        return Ok(None);
    }
    let (more, less) = halfpow::candidates(&mut TraceOps(rec), x, n)?;
    if more != less {
        rec.guard(IrOp::EQ, more, less)?;
    }
    Ok(Some(more))
}

/// `x ** y` on `flt` operands. With a constant finite nonzero exponent: for a half-integer
/// exponent on a base guarded inside `halfpow::base_range`, where the power is finite, the
/// correctly rounded power (ADR 0160), [`inline_half_power`] or a pure call of
/// `helpers::HALF_POW`; else on a base guarded positive, the C library's `pow` (`helpers::POW`,
/// no exponent test per call), its result guarded finite. There `float.__pow__` computes
/// exactly that, and every other base (zero, negative, NaN, out of range) or an overflow exits
/// to the interpreter. Otherwise the `FLT_POW` helper. `base` is the base as the recording met
/// it.
fn flt_pow(rec: &mut Recorder, x: IrRef, y: IrRef, base: Option<f64>) -> RecResult<IrRef> {
    let exponent = rec.ir().const_raw(y).map(f64::from_bits);
    if rec.ty(y) == IrType::FLT
        && let Some(exponent) = exponent
        && exponent.is_finite()
        && exponent != 0.0
    {
        if let Some(n) = halfpow::twice(exponent) {
            let (low, high) = halfpow::base_range(n);
            let (low, high) = (rec.kflt(low)?, rec.kflt(high)?);
            rec.guard(IrOp::GE, x, low)?;
            rec.guard(IrOp::LE, x, high)?;
            if let Some(power) = inline_half_power(rec, x, n, base)? {
                return Ok(power);
            }
            return helpers::call(rec, helpers::HALF_POW, &[x, y]);
        }
        let zero = rec.kflt(0.0)?;
        rec.guard(IrOp::GT, x, zero)?;
        let result = helpers::call(rec, helpers::POW, &[x, y])?;
        let infinity = rec.kflt(f64::INFINITY)?;
        rec.guard(IrOp::LT, result, infinity)?;
        return Ok(result);
    }
    let boxed = helpers::call(rec, helpers::FLT_POW, &[x, y])?;
    rec.emit(IrOp::UNBOX, IrType::FLT.guarded(), boxed.0, 0)
}

/// Guards that the `flt` divisor `y` is not zero (`ZeroDivisionError` exits to the
/// interpreter, which raises it).
fn nonzero(rec: &mut Recorder, y: IrRef) -> RecResult<()> {
    let zero = rec.kflt(0.0)?;
    rec.guard(IrOp::NE, y, zero)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn javascript_opcodes_are_not_arithmetic() {
        for op in [
            Op::JS_BINOP,
            Op::JS_BINOP_K,
            Op::JS_UNARY,
            Op::JS_BR_TRUTHY,
            Op::JS_BR_CMP,
            Op::JS_BUILD_OBJECT,
            Op::JS_GET_PROP,
            Op::JS_SET_PROP,
            Op::JS_LOAD_METHOD,
            Op::JS_GET_ELEM,
            Op::JS_SET_ELEM,
        ] {
            assert!(binop(op).is_none(), "{} has no Python operator", op.name());
            assert!(!crate::record::is_arith_byte(op as u8), "{}", op.name());
        }
    }

    #[test]
    fn python_arithmetic_opcodes_keep_their_operators() {
        assert_eq!(binop(Op::from_u8(0x70).expect("opcode")), Some(BinOp::Add));
        assert_eq!(binop(Op::from_u8(0xbc).expect("opcode")), Some(BinOp::Or));
    }
}
