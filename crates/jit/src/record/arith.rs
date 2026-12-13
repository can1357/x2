//! Recording arithmetic, unary operators and value-producing comparisons
//! (`docs/contracts/jit-ir.md` §3.5 "arithmetic", "unary", "compares").
//!
//! Operands are read in `before`: `int`, `float` and `bool` values are loaded typed (a bool is
//! the constant of its value); anything else runs through `CALLG`. `after` reads the result
//! the interpreter produced and emits the operation specialised to it:
//!
//! - `int` × `int`: `ADDOV SUBOV MULOV` (overflow exits), `FLOORDIV MOD` (zero divisor and
//!   overflow exit), `PSHL PSAR` (negative count and overflow exit), `BAND BOR BXOR`; true
//!   division of two immediate ints converts both to `flt`. Larger ints use checked `i64`
//!   operations where possible, otherwise Python's arbitrary-precision arithmetic.
//! - `float` or mixed: `CONV int→flt`, then `ADD SUB MUL`, `/` as `NE b, 0.0` + `DIV`, `//` and
//!   `%` as the guard plus the `FLT_FLOORDIV`/`FLT_MOD` helpers, `**` through `FLT_POW` and an
//!   unbox of its result (a complex result exits).
//! - Small constant powers of immediate ints use checked multiplication or shift. Other
//!   integer `**`, true division of wide integers and a float beside an int beyond 64 bits
//!   use the exact numeric helper; `@` uses generic dispatch.
//! - `list + list` of exact lists: the `list_concat` helper.
//! - `str + str` of exact strs: both guarded `str`, then the `str_concat` helper; `str % args`
//!   that needs no Python ([`helpers::percent_leaf`]): a constant `str_plan` or `str_mod`.
//! - Unary: checked integer negation, `BNOT`, float `NEG`; unary `+` preserves exact ints
//!   and floats. Inverting a bool goes through the VM's warning machinery.
//! - Register and pool comparisons guard the observed outcome on exact numbers and strings;
//!   rich special methods retain their result object. `is`/`is not` use boxed identity unless
//!   the guarded types already distinguish `None`.

use abi::{BranchSense, CmpFlags, CmpOp, Kind, Op, Value};
use objects::BuiltinType;
use objects::Gc;
use objects::compare::RichOp;
use objects::halfpow;
use objects::number::OperatorForm;
use objects::string::Str;
use vm::dunder::Operator;

use crate::helpers;
use crate::ir::ops::{FPM_SQRT, FPM_TRUNC, conv_mode};
use crate::ir::{Field, IrOp, IrRef, IrType};
use crate::record::calls::{self, OperandRef};
use crate::record::js::bigint::ProductMod;
use crate::record::{
    Abort, Group, Insn, Mode, Pending, RecResult, Recorder, Scratch, access, case_eq, decode,
    generic,
};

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
        r: compare_load(rec, x, true)?,
    };
    let b = OperandRef {
        value: vy,
        r: compare_load(rec, y, true)?,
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

/// JavaScript Number exponentiation, shared by `**` and `Math.pow`.
pub(super) fn js_pow(rec: &mut Recorder, x: IrRef, y: IrRef, (a, b): (Value, Value)) -> RecResult<IrRef> {
    let numeric = |v: Value| {
        if v.is_int() { v.as_int() as f64 }
        else if v.is_float() { v.as_f64() }
        else if v.is_undefined() { f64::NAN }
        else { f64::from(v == Value::TRUE) }
    };
    let exponent = rec.ir().const_bits(y).map(Value::from_bits).map(numeric);
    if exponent == Some(0.0) {
        return rec.kint(1);
    }
    if exponent.is_some_and(f64::is_nan) {
        return rec.kflt(f64::NAN);
    }
    if let Some(power @ (1.0 | 2.0 | 3.0)) = exponent {
        if rec.ty(x) == IrType::INT && a.is_int()
            && a.as_int().checked_pow(power as u32).and_then(Value::int).is_some()
        {
            // Fitting powers of immediate integers have no rounding or negative zero.
            let int = IrType::INT.guarded();
            if power == 1.0 { return Ok(x); }
            let square = rec.emit(IrOp::MULOV, int, x.0, x.0)?;
            return if power == 2.0 { Ok(square) } else { rec.emit(IrOp::MULOV, int, x.0, square.0) };
        }
        if !numeric(a).is_nan() {
            let x = to_flt(rec, x)?;
            rec.guard(IrOp::EQ, x, x)?;
            if power == 1.0 { return Ok(x); }
            let square = rec.emit(IrOp::MUL, IrType::FLT, x.0, x.0)?;
            return if power == 2.0 { Ok(square) } else { rec.emit(IrOp::MUL, IrType::FLT, x.0, square.0) };
        }
    }

    let x = to_flt(rec, x)?;
    let y = to_flt(rec, y)?;
    let exp = exponent.unwrap_or_else(|| numeric(b));
    let limit = vm::js_runtime::JS_POW_INTEGER_LIMIT;
    if numeric(a) >= 0.0 && exp.is_finite() && exp.abs() != 0.5
        && (!(0.0..=limit).contains(&exp) || exp.trunc() != exp)
    {
        let zero = rec.kflt(0.0)?;
        // A nonnegative base and these exponents never produce a NaN payload to canonicalize.
        rec.guard(IrOp::GE, x, zero)?;
        if exponent.is_none() {
            if exp < 0.0 {
                let inf = rec.kflt(f64::NEG_INFINITY)?;
                let root = rec.kflt(-0.5)?;
                rec.guard(IrOp::LT, y, zero)?;
                rec.guard(IrOp::GT, y, inf)?;
                rec.guard(IrOp::NE, y, root)?;
            } else if exp > limit {
                let start = rec.kflt(limit)?;
                let inf = rec.kflt(f64::INFINITY)?;
                rec.guard(IrOp::GT, y, start)?;
                rec.guard(IrOp::LT, y, inf)?;
            } else {
                let root = rec.kflt(0.5)?;
                let trunc = rec.emit(IrOp::FPMATH, IrType::FLT, y.0, FPM_TRUNC)?;
                rec.guard(IrOp::GT, y, zero)?;
                rec.guard(IrOp::NE, y, trunc)?;
                rec.guard(IrOp::NE, y, root)?;
            }
        }
        return helpers::call(rec, helpers::natives::JS_POW_LIBM, &[x, y]);
    }
    helpers::call(rec, helpers::JS_POW, &[x, y])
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

/// Both outcomes stay on trace when a comparison is used as a value. Only exact numbers
/// reach here; reflection is valid even for unordered IEEE comparisons.
pub(super) fn numeric_predicate(rec: &mut Recorder, op: CmpOp, x: IrRef, y: IrRef) -> RecResult<IrRef> {
    let (op, left, right) = match op {
        CmpOp::Eq => (IrOp::CMPEQ, x, y),
        CmpOp::Ne => (IrOp::CMPNE, x, y),
        CmpOp::Lt => (IrOp::CMPLT, x, y),
        CmpOp::Le => (IrOp::CMPLE, x, y),
        CmpOp::Gt => (IrOp::CMPLT, y, x),
        CmpOp::Ge => (IrOp::CMPLE, y, x),
        _ => return Err(Abort("not a numeric predicate")),
    };
    rec.emit(op, IrType::BOOL, left.0, right.0)
}

/// The comparison and operand order of a value-producing comparison instruction.
fn compare_flags(insn: &Insn) -> RecResult<CmpFlags> {
    let op = match insn.op {
        Op::CMP_K => {
            return CmpFlags::from_u8(insn.x as u8)
                .ok_or(Abort("bad constant comparison flags"));
        }
        Op::CMP_EQ => CmpOp::Eq,
        Op::CMP_NE => CmpOp::Ne,
        Op::CMP_LT => CmpOp::Lt,
        Op::CMP_LE => CmpOp::Le,
        Op::CMP_GT => CmpOp::Gt,
        Op::CMP_GE => CmpOp::Ge,
        Op::CMP_IS => CmpOp::Is,
        Op::CMP_IS_NOT => CmpOp::IsNot,
        Op::CMP_IN => CmpOp::In,
        Op::CMP_NOT_IN => CmpOp::NotIn,
        _ => return Err(Abort("not a comparison")),
    };
    Ok(CmpFlags::new(op, BranchSense::IfTrue))
}

/// The original object for a comparison or user-defined operator. In particular a
/// heap constant passed to a special method must retain its identity.
fn compare_load(
    rec: &mut Recorder,
    (constant, slot): (Option<Value>, usize),
    typed: bool,
) -> RecResult<IrRef> {
    match constant {
        Some(k) => rec.constant(k),
        None if typed => rec.get(slot),
        None => rec.get_val(slot),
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

type IntOperand = (Option<Value>, usize);

/// Preserve the load/unbox pair that forms an accumulator's i64 PHI. Other boxed
/// operands need neither a helper call nor a change to the original slot's identity.
fn signed_operand(rec: &mut Recorder, arg: IntOperand, dst: usize, wide: bool) -> RecResult<IrRef> {
    let (constant, slot) = arg;
    if !wide || constant.is_some() || rec.holds_wide(slot) || !rec.value(slot).is_bigint() {
        return operand(rec, constant, slot);
    }
    if dst == slot {
        let boxed = rec.get_val(slot)?;
        return access::as_wide(rec, boxed);
    }
    let n = inline_value(rec.value(slot)).ok_or(Abort("non-inline signed operand"))?;
    let [low, high] = words(rec, arg, n)?;
    let expected = sign(rec, low)?;
    rec.guard(IrOp::EQ, high, expected)?;
    Ok(low)
}

/// Powers that can stay in the immediate representation.
#[derive(Debug, PartialEq, Eq)]
enum IntPower {
    Zero,
    Identity,
    Square,
    Cube,
    Shift(i64),
}

impl IntPower {
    /// Select a lowering only when it also fits the immediate range at record time.
    fn select(base: i64, constant_base: bool, exponent: i64) -> Option<Self> {
        match exponent {
            0 => Some(Self::Zero),
            1 => Some(Self::Identity),
            n if constant_base
                && base == 2
                && (2..=i64::from(Value::INT_MAX.ilog2())).contains(&n) =>
            {
                Some(Self::Shift(n))
            }
            2 | 3 => {
                // A cube that fits never needs a square outside the immediate range.
                Value::int(base.checked_pow(exponent as u32)?)?;
                Some(if exponent == 2 { Self::Square } else { Self::Cube })
            }
            _ => None,
        }
    }

    /// `x` is already guarded to be an exact immediate int, even for `x ** 0`.
    fn emit(self, rec: &mut Recorder, x: IrRef) -> RecResult<IrRef> {
        let guarded = IrType::INT.guarded();
        match self {
            Self::Zero => rec.kint(1),
            Self::Identity => Ok(x),
            Self::Square | Self::Cube => {
                let square = rec.emit(IrOp::MULOV, guarded, x.0, x.0)?;
                if matches!(self, Self::Cube) {
                    rec.emit(IrOp::MULOV, guarded, square.0, x.0)
                } else {
                    Ok(square)
                }
            }
            Self::Shift(n) => {
                let one = rec.kint(1)?;
                let count = rec.ki64(n)?;
                rec.emit(IrOp::PSHL, guarded, one.0, count.0)
            }
        }
    }
}

fn observed(rec: &Recorder, (constant, slot): IntOperand) -> Value {
    constant.unwrap_or_else(|| rec.value(slot))
}

/// Only the dedicated Python tags prove there is no subclass dispatch.
fn inline_value(v: Value) -> Option<i128> {
    if v.is_int() {
        Some(i128::from(v.as_int()))
    } else {
        Gc::<objects::int::BigInt>::exact(v)?.inline()
    }
}

fn raw(rec: &mut Recorder, op: IrOp, a: IrRef, b: IrRef) -> RecResult<IrRef> {
    rec.emit(op, IrType::I64, a.0, b.0)
}

fn sign(rec: &mut Recorder, w: IrRef) -> RecResult<IrRef> {
    let n = rec.ki64(63)?;
    raw(rec, IrOp::BSAR, w, n)
}

fn field(rec: &mut Recorder, object: IrRef, field: Field, ty: IrType) -> RecResult<IrRef> {
    rec.emit(IrOp::FLOAD, ty, object.0, field as u16)
}

/// Both words of an exact i128. Read the original object without replacing its slot:
/// aliases, identity comparisons and deoptimisation still see the same object.
fn words(rec: &mut Recorder, arg: IntOperand, n: i128) -> RecResult<[IrRef; 2]> {
    if arg.0.is_some() {
        return Ok([rec.ki64(n as i64)?, rec.ki64((n >> 64) as i64)?]);
    }
    if rec.holds_wide(arg.1) || rec.value(arg.1).is_int() {
        let low = operand(rec, None, arg.1)?;
        let low = access::widen(rec, low)?;
        return Ok([low, sign(rec, low)?]);
    }
    let object = rec.get(arg.1)?;
    access::inline_int_words(rec, object)
}

/// Signed i64 compares in trees need just the payload compare once each upper word
/// has been proved its sign. For larger i128s, compare signed high words first and
/// unsigned low words only on a tie. `Scratch` uses a signed comparison in both cases.
pub(super) fn inline_compare(
    rec: &mut Recorder,
    (a, b): (IntOperand, IntOperand),
) -> RecResult<Option<Scratch>> {
    let (va, vb) = (observed(rec, a), observed(rec, b));
    if !(va.is_bigint() || vb.is_bigint()
        || (a.0.is_none() && rec.holds_wide(a.1))
        || (b.0.is_none() && rec.holds_wide(b.1)))
    {
        return Ok(None);
    }
    let (Some(na), Some(nb)) = (inline_value(va), inline_value(vb)) else {
        return Ok(None);
    };
    let [al, ah] = words(rec, a, na)?;
    let [bl, bh] = words(rec, b, nb)?;
    let (x, y) = if i64::try_from(na).is_ok() && i64::try_from(nb).is_ok() {
        let sa = sign(rec, al)?;
        let sb = sign(rec, bl)?;
        rec.guard(IrOp::EQ, ah, sa)?;
        rec.guard(IrOp::EQ, bh, sb)?;
        (al, bl)
    } else if na >> 64 == nb >> 64 {
        rec.guard(IrOp::EQ, ah, bh)?;
        let bias = rec.ki64(i64::MIN)?;
        (raw(rec, IrOp::BXOR, al, bias)?, raw(rec, IrOp::BXOR, bl, bias)?)
    } else {
        rec.guard(IrOp::NE, ah, bh)?;
        (ah, bh)
    };
    Ok(Some(Scratch { x, y, mode: Mode::Numeric { flt: false } }))
}

/// The low 64 bits under a `& ((1 << 64) - 1)`. `aux == 2` is a positive
/// two-limb magnitude: its low limb has the same interpretation as an inline i128's
/// low word. The guard excludes negative magnitudes and the external representation.
fn masked_low(rec: &mut Recorder, a: IntOperand) -> RecResult<IrRef> {
    let v = observed(rec, a);
    if (a.0.is_some() || v.is_int() || rec.holds_wide(a.1))
        && let Some(n) = inline_value(v)
    {
        return Ok(words(rec, a, n)?[0]);
    }
    let object = compare_load(rec, a, true)?;
    let aux = field(rec, object, Field::HdrAux, IrType::U32)?;
    let except_two = access::k32(rec, !2)?;
    let other = rec.emit(IrOp::BAND, IrType::U32, aux.0, except_two.0)?;
    let zero = access::k32(rec, 0)?;
    rec.guard(IrOp::EQ, other, zero)?;
    field(rec, object, Field::IntLow, IrType::I64)
}

/// The carry out of `a+b` (or borrow out of `a-b`), from the three word signs.
fn carry(rec: &mut Recorder, a: IrRef, b: IrRef, result: IrRef, sub: bool) -> RecResult<IrRef> {
    // Carry = ((a & b) | ((a | b) & ~sum)) >> 63.
    // Borrow is the carry from (~a) + b (whose sum is ~difference).
    let a = if sub { rec.emit(IrOp::BNOT, IrType::I64, a.0, 0)? } else { a };
    let inverse = if sub { result } else { rec.emit(IrOp::BNOT, IrType::I64, result.0, 0)? };
    let both = raw(rec, IrOp::BAND, a, b)?;
    let either = raw(rec, IrOp::BOR, a, b)?;
    let propagated = raw(rec, IrOp::BAND, either, inverse)?;
    let carries = raw(rec, IrOp::BOR, both, propagated)?;
    let count = rec.ki64(63)?;
    raw(rec, IrOp::BSHR, carries, count)
}

/// Keep exact integer arithmetic in native words. Each instruction still has a full
/// Python result at side exits: NEWBIGINT and its initial stores can sink as a group.
fn inline_binary(
    rec: &mut Recorder,
    op: BinOp,
    a: IntOperand,
    b: IntOperand,
) -> RecResult<Option<Scratch>> {
    let (va, vb) = (observed(rec, a), observed(rec, b));
    if !(va.is_bigint() || vb.is_bigint()) {
        return Ok(None);
    }
    let (na, nb) = (inline_value(va), inline_value(vb));
    let mask = Some(i128::from(u64::MAX));
    let mask_args = if op != BinOp::And {
        None
    } else if nb == mask {
        Some((a, b, va))
    } else if na == mask {
        Some((b, a, vb))
    } else {
        None
    };
    let mut magnitude = None;
    let [low, high] = if let Some((x, m, v)) = mask_args {
        if !(v.is_int() || Gc::<objects::int::BigInt>::exact(v)
            .is_some_and(|obj| matches!(obj.header().aux(), 0 | 2)))
        {
            return Ok(None);
        }
        let [ml, mh] = words(rec, m, i128::from(u64::MAX))?;
        let (ones, z) = (rec.ki64(-1)?, rec.ki64(0)?);
        rec.guard(IrOp::EQ, mh, z)?;
        rec.guard(IrOp::EQ, ml, ones)?;
        [masked_low(rec, x)?, z]
    } else {
        let (Some(na), Some(nb)) = (na, nb) else { return Ok(None) };
        let from_new = |rec: &mut Recorder, (c, s): IntOperand| {
            c.is_none() && rec.peek(s).is_some_and(|r| rec.ir().op(r) == IrOp::NEWBIGINT)
        };
        // Keep the existing compact, signed i64 loop-carried arithmetic when sufficient.
        if let (Ok(x), Ok(y)) = (i64::try_from(na), i64::try_from(nb))
            && !from_new(rec, a) && !from_new(rec, b)
        {
            let stays_signed = match op {
                BinOp::Add => x.checked_add(y).is_some(),
                BinOp::Sub => x.checked_sub(y).is_some(),
                BinOp::Mul => x.checked_mul(y).is_some(),
                _ => true,
            };
            if stays_signed {
                return Ok(None);
            }
        }
        let word = |n: i128| (i128::from(i64::MIN)..=i128::from(u64::MAX)).contains(&n);
        match op {
            BinOp::Add | BinOp::Sub => {
                let sub = op == BinOp::Sub;
                let head = if sub { (na >> 64) - (nb >> 64) } else { (na >> 64) + (nb >> 64) };
                if i64::try_from(head).is_err()
                    || (if sub { na.checked_sub(nb) } else { na.checked_add(nb) }).is_none()
                {
                    return Ok(None);
                }
                let [al, ah] = words(rec, a, na)?;
                let [bl, bh] = words(rec, b, nb)?;
                let low = raw(rec, if sub { IrOp::SUB } else { IrOp::ADD }, al, bl)?;
                let carry = carry(rec, al, bl, low, sub)?;
                let checked = if sub { IrOp::SUBOV } else { IrOp::ADDOV };
                let high = rec.emit(checked, IrType::I64.guarded(), ah.0, bh.0)?;
                [low, rec.emit(checked, IrType::I64.guarded(), high.0, carry.0)?]
            }
            BinOp::Mul if word(na) && word(nb) => {
                let [al, ah] = words(rec, a, na)?;
                let [bl, bh] = words(rec, b, nb)?;
                // Each operand is either an unsigned word (high zero) or a signed
                // word (high == low >> 63). No sign guard on a signed random key.
                let unsigned = |rec: &mut Recorder, n, arg| n >= 0
                    && (n > i128::from(i64::MAX) || from_new(rec, arg));
                let (au, bu) = (unsigned(rec, na, a), unsigned(rec, nb, b));
                let z = rec.ki64(0)?;
                let ax = if au { z } else { sign(rec, al)? };
                let bx = if bu { z } else { sign(rec, bl)? };
                rec.guard(IrOp::EQ, ah, ax)?;
                rec.guard(IrOp::EQ, bh, bx)?;
                let low = raw(rec, IrOp::MUL, al, bl)?;
                let mut high = raw(rec, IrOp::UMULH, al, bl)?;
                if !au {
                    let fix = raw(rec, IrOp::BAND, ax, bl)?;
                    high = raw(rec, IrOp::SUB, high, fix)?;
                }
                if !bu {
                    let fix = raw(rec, IrOp::BAND, bx, al)?;
                    high = raw(rec, IrOp::SUB, high, fix)?;
                }
                if au && bu {
                    // Beyond i128::MAX, the exact positive product has the very same
                    // two payload words but aux=2 rather than zero.
                    let s = sign(rec, high)?;
                    let two = rec.ki64(2)?;
                    let aux = raw(rec, IrOp::BAND, s, two)?;
                    magnitude = Some(rec.emit(IrOp::CONV, IrType::U32, aux.0,
                        conv_mode(IrType::I64, IrType::U32))?);
                }
                [low, high]
            }
            BinOp::And | BinOp::Or | BinOp::Xor => {
                let ir = match op { BinOp::And => IrOp::BAND, BinOp::Or => IrOp::BOR, _ => IrOp::BXOR };
                let [al, ah] = words(rec, a, na)?;
                let [bl, bh] = words(rec, b, nb)?;
                [raw(rec, ir, al, bl)?, raw(rec, ir, ah, bh)?]
            }
            BinOp::RShift if u64::try_from(na).is_ok() && (0..64).contains(&nb) => {
                let [al, ah] = words(rec, a, na)?;
                let [bl, bh] = words(rec, b, nb)?;
                let z = rec.ki64(0)?;
                rec.guard(IrOp::EQ, ah, z)?;
                rec.guard(IrOp::EQ, bh, z)?;
                let width = rec.ki64(64)?;
                rec.guard(IrOp::ULT, bl, width)?;
                [raw(rec, IrOp::BSHR, al, bl)?, z]
            }
            _ => return Ok(None),
        }
    };
    Ok(Some(Scratch { x: low, y: high, mode: Mode::IntWords { magnitude } }))
}

/// Publish the canonical immediate or a fresh (sinkable) integer shell. A low word
/// alone proves non-immediacy when it is outside the signed 47-bit range, even when
/// the upper word varies: a discarded product need not inspect its upper half here.
fn finish_words(
    rec: &mut Recorder, dst: usize, low: IrRef, high: IrRef, magnitude: Option<IrRef>, result: Value,
) -> RecResult<()> {
    let value = if result.is_int() {
        let extended = sign(rec, low)?;
        rec.guard(IrOp::EQ, high, extended)?;
        if let Some(aux) = magnitude {
            let zero = access::k32(rec, 0)?;
            rec.guard(IrOp::EQ, aux, zero)?;
        }
        access::narrow(rec, low)?
    } else {
        if inline_value(result).is_some_and(|n| Value::int(n as i64).is_none()) {
            let bias = rec.ki64(-Value::INT_MIN)?;
            let range = rec.ki64(Value::INT_MAX - Value::INT_MIN + 1)?;
            let biased = raw(rec, IrOp::ADD, low, bias)?;
            rec.guard(IrOp::UGE, biased, range)?;
        } else {
            // Includes a positive full-width u128 product. If its high word equals
            // the sign of the low word, the low word must itself be non-immediate.
            let ext = sign(rec, low)?;
            rec.guard(IrOp::NE, high, ext)?;
        }
        let rt = access::runtime(rec);
        let class = rec.kobj(rt.ty(BuiltinType::Int).value(rt))?;
        let object = rec.emit(IrOp::NEWBIGINT, IrType::BIGINT.guarded(), class.0, 0)?;
        for (id, r) in [(Field::IntLow, low), (Field::IntHigh, high)] {
            let at = rec.emit(IrOp::FREF, IrType::PTR, object.0, id as u16)?;
            rec.emit(IrOp::FSTORE, IrType::NIL, at.0, r.0)?;
        }
        if let Some(aux) = magnitude {
            let at = rec.emit(IrOp::FREF, IrType::PTR, object.0, Field::HdrAux as u16)?;
            rec.emit(IrOp::FSTORE, IrType::NIL, at.0, aux.0)?;
        }
        object
    };
    rec.set(dst, value);
    Ok(())
}

/// A Python arithmetic operand paired with a float. A wide int can be rounded once,
/// directly from its signed payload, exactly as `int::to_f64` does. This conversion is
/// *not* valid for rich comparisons or for division of two ints.
fn float_peer(
    rec: &mut Recorder,
    constant: Option<Value>,
    slot: usize,
) -> RecResult<IrRef> {
    let r = if constant.is_some() {
        operand(rec, constant, slot)?
    } else {
        let r = rec.get_val(slot)?;
        access::as_wide(rec, r)?
    };
    rec.emit(
        IrOp::CONV,
        IrType::FLT,
        r.0,
        conv_mode(IrType::I64, IrType::FLT),
    )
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
    // When identity settles equality, distinct guarded kinds cannot compare equal.
    // This includes an unboxed wide int and an unrelated heap type: the former can
    // vary between immediate and BigInt, but can never become that other object.
    if versions.contains(&None) && (a.kind() != b.kind() || !(a.is_heap() && b.is_heap())) {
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

/// Identity with `None` cannot run user code. A typed Python value other than `None`
/// (notably a wide int) needs neither a box nor a comparison against the singleton.
pub(super) fn identity(rec: &mut Recorder, x: IrRef, y: IrRef, negated: bool) -> RecResult<Scratch> {
    let (tx, ty) = (rec.ty(x), rec.ty(y));
    if (tx == IrType::NONE || ty == IrType::NONE) && tx != IrType::VAL && ty != IrType::VAL {
        return Ok(Scratch {
            x: IrRef::NONE_OPERAND,
            y: IrRef::NONE_OPERAND,
            mode: Mode::Known((tx == ty) != negated),
        });
    }
    Ok(Scratch {
        x: rec.boxed(x)?,
        y: rec.boxed(y)?,
        mode: Mode::Identity,
    })
}

/// Both register-register and pool-operand comparisons use the same lowerings. Keep
/// operands in Python source order; changing the operator to its reflection would
/// change special-method dispatch and its possible non-bool result.
fn compare(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if let Some(scratch) = super::case_eq::fused_compare(rec, insn)? {
        rec.scratch = scratch;
        rec.pending = Pending::Arith;
        return Ok(());
    }
    let flags = compare_flags(insn)?;
    let op = flags.op();
    let constant = if insn.op == Op::CMP_K {
        let k = rec
            .code()
            .consts()
            .get(insn.c)
            .copied()
            .ok_or(Abort("bad comparison constant"))?;
        Some(k)
    } else {
        None
    };
    let (left, right) = flags.operands((None, insn.b), (constant, insn.c));
    let value = |(k, slot): (Option<Value>, usize)| k.unwrap_or_else(|| rec.value(slot));
    let (vx, vy) = (value(left), value(right));
    let equality = matches!(op, CmpOp::Eq | CmpOp::Ne);
    let scratch = if matches!(op, CmpOp::Is | CmpOp::IsNot) {
        let x = compare_load(rec, left, false)?;
        let y = compare_load(rec, right, false)?;
        identity(rec, x, y, op == CmpOp::IsNot)?
    } else if matches!(op, CmpOp::In | CmpOp::NotIn) {
        let Some(found) = access::membership_outcome(rec, vx, vy) else {
            return generic::callg(rec, insn);
        };
        let item = match left {
            (Some(k), _) => rec.constant(k)?,
            (None, slot) => access::value_ref(rec, slot)?,
        };
        let container = compare_load(rec, right, vy.is_heap())?;
        access::membership(rec, (item, vx), (container, vy), found)?;
        rec.set(insn.a, crate::ir::IrBuf::kbool(found != (op == CmpOp::NotIn)));
        return Ok(());
    } else {
        let rich = RichOp::from_cmp(op).ok_or(Abort("not a rich comparison"))?;
        // Equality settled by identity is symmetric: its guards may read the
        // register first even when the constant occurs on the left.
        if let Some(settled) = guard_identity_equality(rec, rich, insn.b, insn.c, constant)? {
            match settled {
                IdentityEquality::Known(holds) => {
                    rec.set(insn.a, crate::ir::IrBuf::kbool(holds));
                    return Ok(());
                }
                IdentityEquality::Compare(scratch) => scratch,
            }
        } else if equality && vx.is_str() && vy.is_str() {
            let x = compare_load(rec, left, true)?;
            let y = compare_load(rec, right, true)?;
            let [x, y] = access::str_equal(rec, (x, vx), (y, vy))?;
            Scratch { x, y, mode: if op == CmpOp::Eq { Mode::Identity } else { Mode::Distinct } }
        } else if !equality && vx.is_str() && vy.is_str() {
            let x = compare_load(rec, left, true)?;
            let y = compare_load(rec, right, true)?;
            super::str_order::compare(rec, (x, vx), (y, vy), None)?
        } else if equality
            && objects::bytes::exact_type(access::runtime(rec), vx).is_some()
            && objects::bytes::exact_type(access::runtime(rec), vy).is_some()
        {
            let x = compare_load(rec, left, false)?;
            let y = compare_load(rec, right, false)?;
            Scratch {
                x: access::bytes_equal(rec, x, y)?,
                y: rec.kval(Value::from_bool(op == CmpOp::Eq))?,
                mode: Mode::Identity,
            }
        } else {
            if let Some(scratch) = inline_compare(rec, (left, right))? {
                scratch
            } else if big_numbers(rec, vx, vy) {
                let x = compare_load(rec, left, false)?;
                let y = compare_load(rec, right, false)?;
                Scratch {
                    x: access::num_compare(rec, x, y, rich)?,
                    y: rec.kval(Value::TRUE)?,
                    mode: Mode::Identity,
                }
            } else if numeric(vx) && numeric(vy) {
                let x = compare_load(rec, left, true)?;
                let y = compare_load(rec, right, true)?;
                let (x, y, flt) = unify(rec, x, y)?;
                Scratch {
                    x,
                    y,
                    mode: Mode::Numeric { flt },
                }
            } else {
                if dunder(rec, insn, left, right, Operator::Compare(rich))? {
                    return Ok(());
                }
                return generic::callg(rec, insn);
            }
        }
    };
    rec.scratch = scratch;
    rec.pending = Pending::Arith;
    Ok(())
}

/// Records the operands of an arithmetic, unary or comparison instruction.
pub(super) fn before(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    match insn.op {
        Op::POS | Op::NEG | Op::INVERT => {
            let slot = insn.d as usize;
            let value = rec.value(slot);
            if insn.op == Op::INVERT && value.is_bool() {
                // ~bool emits a configurable warning (possibly an exception) on every use.
                return generic::callg(rec, insn);
            }
            let wide = rec.holds_wide(slot);
            if insn.op == Op::POS && (wide || value.is_bigint()) {
                // Exact int.__pos__ returns its operand, including its object identity.
                let x = if wide {
                    let r = rec.get_val(slot)?;
                    let boxed = rec.boxed(r)?;
                    rec.set(slot, boxed);
                    boxed
                } else {
                    rec.get(slot)?
                };
                rec.set(insn.a, x);
                return Ok(());
            }
            if wide || (value.is_bigint() && access::wide_loadable(value)) {
                // Don't replace a boxed input's slot: the original object may have aliases.
                let x = rec.get_val(slot)?;
                rec.scratch = Scratch {
                    x: access::as_wide(rec, x)?,
                    y: IrRef::NONE_OPERAND,
                    mode: Mode::None,
                };
                rec.pending = Pending::Arith;
                return Ok(());
            }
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
        Op::CMP_IS
        | Op::CMP_IS_NOT
        | Op::CMP_IN
        | Op::CMP_NOT_IN
        | Op::CMP_EQ
        | Op::CMP_NE
        | Op::CMP_LT
        | Op::CMP_LE
        | Op::CMP_GT
        | Op::CMP_GE
        | Op::CMP_K => return compare(rec, insn),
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
            if let Some(words) = inline_binary(rec, binary, (cx, sx), (cy, sy))? {
                rec.scratch = words;
                rec.pending = Pending::Arith;
                return Ok(());
            }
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
                && let Some(lhs_ty) = objects::bytes::exact_type(rt, vx)
                && let Some(rhs_ty) = objects::bytes::exact_type(rt, vy)
            {
                let x = operand(rec, cx, sx)?;
                if lhs_ty == BuiltinType::Bytes
                    && rhs_ty == BuiltinType::Bytes
                    && let Some(super::FreshKind::Slice(source)) =
                        rec.take_fresh(x, insn.next, Some(insn.a))
                {
                    // A suffix ref that survives rollback can be reused. An untouched
                    // suffix register is loaded from the producer's entry slot map.
                    let suffix = if cy.is_some() { None } else { rec.peek(sy) };
                    if suffix.is_none_or(|r| {
                        r.is_const() || rec.fresh_start().is_some_and(|start| r < start)
                    }) {
                        let joined = rec.fuse_previous(|rec| {
                            let [sequence, start, stop] = access::source_refs(rec, &source)?;
                            let step = access::kval(rec, Value::NONE)?;
                            let suffix = match suffix {
                                Some(r) => r,
                                None => operand(rec, cy, sy)?,
                            };
                            let joined = helpers::call(
                                rec,
                                helpers::BYTES_SLICE_ADD,
                                &[sequence, start, stop, step, suffix],
                            )?;
                            rec.guard_accepted(joined)?;
                            Ok(joined)
                        })?;
                        rec.set(insn.a, joined);
                        return Ok(());
                    }
                }
                let y = operand(rec, cy, sy)?;
                let inplace = access::ki64(rec, i64::from(form(op) == OperatorForm::InPlace))?;
                let joined = helpers::call(rec, helpers::BYTES_ADD, &[x, y, inplace])?;
                rec.guard_accepted(joined)?;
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
            if binary == BinOp::Mul
                && form(op) != OperatorForm::InPlace
                && exact_list(vx)
                && vy.is_int()
            {
                let x = operand(rec, cx, sx)?;
                let y = operand(rec, cy, sy)?;
                let repeated = helpers::call(rec, helpers::LIST_REPEAT, &[x, y])?;
                rec.guard_accepted(repeated)?;
                let repeated = rec.emit(IrOp::UNBOX, IrType::LIST.guarded(), repeated.0, 0)?;
                rec.set(insn.a, repeated);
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
            let ints = !vx.is_float() && !vy.is_float();
            let rt = access::runtime(rec);
            // An operand held as a wide int (`i64`) is a number of the int kind whatever its
            // size: it reaches `binary` typed.
            let wide_x = (cx.is_none() && rec.holds_wide(sx))
                || (wide_operands && vx.is_bigint())
                || (vy.is_float() && vx.is_bigint() && access::wide_loadable(vx));
            let wide_y = (cy.is_none() && rec.holds_wide(sy))
                || (wide_operands && vy.is_bigint())
                || (vx.is_float() && vy.is_bigint() && access::wide_loadable(vy));
            if binary == BinOp::Pow
                && vx.is_int()
                && vy.is_int()
                && !wide_x
                && !wide_y
                && (cy.is_some()
                    || rec.peek(sy).is_some_and(|y| y.is_const() && rec.ty(y) == IrType::INT))
                && let Some(power) = IntPower::select(
                    vx.as_int(),
                    cx.is_some() || rec.peek(sx).is_some_and(IrRef::is_const),
                    vy.as_int(),
                )
            {
                let x = operand(rec, cx, sx)?;
                if rec.ty(x) == IrType::INT {
                    let value = power.emit(rec, x)?;
                    rec.set(insn.a, value);
                    return Ok(());
                }
            }
            let big = |v: Value| !v.is_int() && rt.is_exact(v, BuiltinType::Int);
            let integral = |v: Value| v.is_int() || v.is_bool() || big(v);
            let boxed_big = (big(vx) && !wide_x) || (big(vy) && !wide_y);
            // A float beside an int beyond 64 bits has no inline conversion of that int.
            let float_big = (vx.is_float() && big(vy) && !wide_y)
                || (vy.is_float() && big(vx) && !wide_x);
            if binary != BinOp::MatMul
                && ((integral(vx)
                    && integral(vy)
                    && (boxed_big || binary == BinOp::Pow
                        || (binary == BinOp::TrueDiv && (wide_x || wide_y))))
                    || float_big)
            {
                // An exact int beyond the immediate range: the boxed operands, read untyped
                // (the helper checks their kinds), go to the exact numeric lowering once the
                // result is known.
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
            let x = if vy.is_float() && wide_x {
                float_peer(rec, cx, sx)?
            } else {
                signed_operand(rec, (cx, sx), insn.a, wide_operands)?
            };
            let mut y = if vx.is_float() && wide_y {
                float_peer(rec, cy, sy)?
            } else {
                signed_operand(rec, (cy, sy), insn.a, wide_operands)?
            };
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
        | Op::CMP_GE
        | Op::CMP_K => {
            if !result.is_bool() {
                return rec.generic_after(insn);
            }
            let holds = result.as_bool();
            let op = compare_flags(insn)?.op();
            let guard = match mode {
                Mode::Known(known) if known == holds => {
                    rec.set(insn.a, crate::ir::IrBuf::kbool(holds));
                    return Ok(());
                }
                Mode::Identity | Mode::Distinct => {
                    if holds ^ (op == CmpOp::IsNot || mode == Mode::Distinct) {
                        IrOp::EQ
                    } else {
                        IrOp::NE
                    }
                }
                Mode::Numeric { .. } => {
                    let value = if x.is_const() && y.is_const() {
                        crate::ir::IrBuf::kbool(holds)
                    } else {
                        numeric_predicate(rec, op, x, y)?
                    };
                    rec.set(insn.a, value);
                    return Ok(());
                }
                _ => return Err(Abort("comparison without operands")),
            };
            rec.guard(guard, x, y)?;
            rec.set(insn.a, crate::ir::IrBuf::kbool(holds));
            Ok(())
        }
        Op::POS | Op::NEG | Op::INVERT if mode == Mode::BigInt => big_unary(rec, insn, x, result),
        Op::POS | Op::NEG | Op::INVERT => unary(rec, insn, x, result),
        _ if let Mode::IntWords { magnitude } = mode => finish_words(rec, insn.a, x, y, magnitude, result),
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
    let wide = rec.ty(x) == IrType::I64;
    if wide || (rec.ty(x) == IrType::INT && result.is_bigint() && insn.op == Op::NEG) {
        let r = match insn.op {
            Op::NEG if !wide => {
                // Negating the minimum immediate overflows its payload, never i64.
                let x = access::widen(rec, x)?;
                rec.emit(IrOp::NEG, IrType::I64, x.0, 0)?
            }
            Op::NEG if objects::int::to_i64(result).is_some() => {
                let zero = rec.ki64(0)?;
                rec.emit(IrOp::SUBOV, IrType::I64.guarded(), zero.0, x.0)?
            }
            Op::INVERT => rec.emit(IrOp::BNOT, IrType::I64, x.0, 0)?,
            _ => return big_unary(rec, insn, x, result),
        };
        // Publish an immediate or one fresh boxed result, not an independently
        // rematerialized big int at every use of (or exit holding) that result.
        let r = if result.is_int() {
            access::narrow(rec, r)?
        } else {
            rec.boxed(r)?
        };
        rec.set(insn.a, r);
        return Ok(());
    }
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
    if op == BinOp::TrueDiv
        && !flt_operands
        && (rec.ty(x) == IrType::I64 || rec.ty(y) == IrType::I64)
    {
        // Round the exact integer ratio, not the quotient of two independently rounded ints.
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
/// range, or on a float and an int beyond 64 bits: the boxed operands `x` and `y` (`val`)
/// through the exact numeric lowering (`access::int_binary`, which emits its guards), its
/// `val` result to A. Exact integer true division, powers with a negative exponent and a
/// float operand produce floats; anything else (a complex power) goes through `CALLG`.
fn big_binary(rec: &mut Recorder, insn: &Insn, x: IrRef, y: IrRef, result: Value) -> RecResult<()> {
    if !access::runtime(rec).is_exact(result, BuiltinType::Int) && !result.is_float() {
        return rec.generic_after(insn);
    }
    if consume_product(rec, insn, result)? {
        return Ok(());
    }
    let product = product_candidate(rec, insn, x, y, result);
    let value = access::int_binary(rec, insn, x, y)?;
    if result.is_int() || result.is_bigint() {
        rec.int_widths.push((value, objects::int::magnitude_bits(result)));
    }
    rec.product_mod = product;
    rec.set(insn.a, value);
    Ok(())
}

/// The plan for `insn` = `t = x * y` or `t = x ** 2` producing the big int `result` when the
/// next instruction is `% m` of `t` and nothing reads `t` after it: [`consume_product`] then
/// rolls the product back and records one `int_mulmod` call. The group starts after the
/// operand loads, so the factors survive the rollback; every exit of the fused call resumes at
/// the product.
fn product_candidate(
    rec: &Recorder,
    insn: &Insn,
    x: IrRef,
    y: IrRef,
    result: Value,
) -> Option<ProductMod> {
    if !result.is_bigint()
        || form(insn.op) != OperatorForm::Binary
        || !rec.frames.is_empty()
        || rec.elided.is_some()
        || rec.snap_override.is_some()
    {
        return None;
    }
    let factors = match binop(insn.op)? {
        BinOp::Mul => [x, y],
        BinOp::Pow
            if constant_second(insn.op)
                && rec.code().consts().get(insn.c).copied() == Value::int(2) =>
        {
            [x, x]
        }
        _ => return None,
    };
    let consumer = decode(rec.code(), insn.next)?;
    let modulus_apart = match consumer.op {
        Op::MODVV => consumer.c != insn.a,
        Op::MODVK => true,
        _ => false,
    };
    if !modulus_apart
        || consumer.b != insn.a
        || !case_eq::writes_die(rec, &consumer, Some(consumer.a), None, &[insn.a])
    {
        return None;
    }
    Some(ProductMod {
        group: Group {
            start: rec.ir.nins(),
            slots: rec.slots.clone(),
            pc: insn.pc,
        },
        factors,
        cell: None,
        consumer: consumer.pc,
        count: rec.count + 1,
        callgs: rec.callgs,
    })
}

/// `A = t % m` (`insn`, whose int `result` the interpreter produced) as the planned product's
/// consumer ([`product_candidate`]): the product rolled back and `int_mulmod(x, y, m)` with its
/// `MISSING` guard (a replay from the product) in its place. False, with nothing emitted, for
/// any other instruction.
fn consume_product(rec: &mut Recorder, insn: &Insn, result: Value) -> RecResult<bool> {
    let Some(plan) = rec.product_mod.take() else {
        return Ok(false);
    };
    if plan.consumer != insn.pc
        || plan.count != rec.count
        || plan.callgs != rec.callgs
        || !rec.frames.is_empty()
        || result.is_float()
    {
        return Ok(false);
    }
    case_eq::restart(rec, plan.group);
    let modulus = match insn.op {
        Op::MODVK => {
            let value = rec
                .code()
                .consts()
                .get(insn.c)
                .copied()
                .ok_or(Abort("modulus constant"))?;
            rec.constant(value)?
        }
        _ => rec.get_val(insn.c)?,
    };
    let modulus = rec.boxed(modulus)?;
    let [a, b] = plan.factors;
    let value = helpers::call(rec, helpers::bigint::INT_MULMOD, &[a, b, modulus])?;
    let missing = rec.kval(Value::MISSING)?;
    rec.guard(IrOp::NE, value, missing)?;
    rec.pc = insn.pc;
    rec.needsnap = true;
    rec.set(insn.a, value);
    Ok(true)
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
/// exactly that; a native multiply or sqrt is not guaranteed to round like C `pow`. Every
/// other base (zero, negative, NaN, out of range) or an overflow exits to the interpreter.
/// Otherwise the `FLT_POW` helper. `base` is the base as the recording met it.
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
            Op::BUILD_DICT_SHAPE,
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

    #[test]
    fn small_int_powers_fit_the_immediate_result() {
        assert_eq!(IntPower::select(0, false, 0), Some(IntPower::Zero));
        assert_eq!(
            IntPower::select(Value::INT_MIN, false, 1),
            Some(IntPower::Identity)
        );
        assert_eq!(
            IntPower::select(-(1 << 23) + 1, false, 2),
            Some(IntPower::Square)
        );
        assert_eq!(IntPower::select(-(1 << 23), false, 2), None);
        assert_eq!(IntPower::select(-41_285, false, 3), Some(IntPower::Cube));
        assert_eq!(IntPower::select(-41_286, false, 3), None);
        assert_eq!(IntPower::select(0, false, -1), None);
    }

    #[test]
    fn int_power_shift_needs_a_known_base_two_and_fitting_count() {
        let max = i64::from(Value::INT_MAX.ilog2());
        assert_eq!(IntPower::select(2, true, max), Some(IntPower::Shift(max)));
        assert_eq!(IntPower::select(2, true, max + 1), None);
        assert_eq!(IntPower::select(2, false, max), None);
        assert_eq!(IntPower::select(3, true, 4), None);
    }
}
