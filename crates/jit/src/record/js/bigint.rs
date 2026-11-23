//! JavaScript `BigInt` operators in traces: arithmetic, bitwise and shift `JS_BINOP`s, the
//! numeric `JS_UNARY`s, comparisons and truth tests of `BigInt` operands
//! (`docs/contracts/jit.md` "JavaScript BigInt").
//!
//! A `BigInt` is an integer-layout object of the registered `BigInt` type. One that fits a
//! machine word (its `i128` payload inline: header `aux` 0, the high word the sign of the
//! low) is unboxed to an `i64` ([`unbox`]): a type guard, an `aux` guard, both payload words
//! and a sign guard. The operation then runs on `i64` with Python's guarded operators
//! (`ADDOV SUBOV MULOV FLOORDIV MOD PSHL PSAR`; JS truncation becomes floor division under
//! guards on the observed operand signs) and its result is boxed as a fresh `NEWBIGINT` with
//! its two payload stores ([`boxed`]). `opt::mem` forwards those stores and the fresh header
//! to the next unbox, so a chain of operations never reads memory, and `opt::sink` removes
//! the allocations only exits see. An overflow, or a value that is no longer word-sized,
//! leaves the trace at the instruction.
//!
//! Operands or results beyond a word at record time go through the `js_bigint_*` helpers on
//! the boxed values (`helpers::bigints`), which raise the `RangeError`s themselves.
//! `>>>`, unary `+` and a `BigInt` mixed with another type throw `TypeError`s: the runtime
//! decides those (`CALLG`).

use abi::{Kind, Value};
use compiler::opflags::{
    JS_OP_ADD, JS_OP_BITAND, JS_OP_BITOR, JS_OP_BITXOR, JS_OP_DIV, JS_OP_GE, JS_OP_GT, JS_OP_LE,
    JS_OP_LT, JS_OP_MOD, JS_OP_MUL, JS_OP_POW, JS_OP_SHL, JS_OP_SHR, JS_OP_SUB, JS_UNARY_BITNOT,
    JS_UNARY_DEC, JS_UNARY_INC, JS_UNARY_NEG, JS_UNARY_TONUMERIC,
};
use objects::compare::RichOp;
use objects::{Gc, Type};
use vm::js_runtime;

use super::{Operand, vm};
use crate::helpers::{self, bigints};
use crate::ir::field::Field;
use crate::ir::{IrOp, IrRef, IrType};
use crate::record::{Abort, Mode, RecResult, Recorder, Scratch, access};

/// A `BigInt` value as the recorder lowers it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Big {
    /// Fits a machine word: the unboxed lowering.
    Word(i64),
    /// Beyond a machine word: the helpers.
    Wide,
}

/// The registered `BigInt` type.
fn bigint_type(rec: &Recorder) -> Option<Gc<Type>> {
    vm(rec).registered_type(&js_runtime::JS_BIGINT_TYPE)
}

/// What `value` is when it is a `BigInt`.
pub(super) fn classify(rec: &Recorder, value: Value) -> Option<Big> {
    if value.kind() != Kind::Obj || Some(access::runtime(rec).type_of(value)) != bigint_type(rec) {
        return None;
    }
    let object = objects::int::js_object(value)?;
    Some(match object.inline().and_then(|n| i64::try_from(n).ok()) {
        Some(n) => Big::Word(n),
        None => Big::Wide,
    })
}

/// Guards that the heap ref `r` is a `BigInt`.
pub(super) fn guard_class(rec: &mut Recorder, r: IrRef) -> RecResult<()> {
    let ty = bigint_type(rec).ok_or(Abort("BigInt is not registered"))?;
    let loaded = rec.emit(IrOp::FLOAD, IrType::PTR, r.0, Field::HdrType as u16)?;
    let class = access::kptr(rec, ty.header_ptr().as_ptr() as usize)?;
    rec.guard(IrOp::EQ, loaded, class)
}

/// The `BigInt` operand as a typed `obj`, its type guarded (a constant as it is).
fn object(rec: &mut Recorder, operand: Operand) -> RecResult<IrRef> {
    let r = operand.load(rec)?;
    if !r.is_const() {
        guard_class(rec, r)?;
    }
    Ok(r)
}

/// The `BigInt` operand as a `val` for a helper, which checks its type.
fn value(rec: &mut Recorder, operand: Operand) -> RecResult<IrRef> {
    match operand.constant {
        Some(constant) => rec.constant(constant),
        None => rec.get_val(operand.slot),
    }
}

/// The word-sized `BigInt` operand whose value is `n` now as an `i64`.
fn word(rec: &mut Recorder, operand: Operand, n: i64) -> RecResult<IrRef> {
    if operand.constant.is_some() {
        return rec.ki64(n);
    }
    let r = object(rec, operand)?;
    unbox(rec, r)
}

/// The value of the `BigInt` `r` (type guarded) as an `i64`: guards that its payload is
/// inline and that the high word is the sign of the low one.
fn unbox(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, r.0, Field::HdrAux as u16)?;
    let inline = access::k32(rec, 0)?;
    rec.guard(IrOp::EQ, aux, inline)?;
    let low = rec.emit(IrOp::FLOAD, IrType::I64, r.0, Field::IntLow as u16)?;
    let high = rec.emit(IrOp::FLOAD, IrType::I64, r.0, Field::IntHigh as u16)?;
    let sign = sign_of(rec, low)?;
    rec.guard(IrOp::EQ, high, sign)?;
    Ok(low)
}

/// The sign word of the `i64` `w` (0 or -1).
fn sign_of(rec: &mut Recorder, w: IrRef) -> RecResult<IrRef> {
    let count = rec.ki64(63)?;
    rec.emit(IrOp::BSAR, IrType::I64, w.0, count.0)
}

/// A new `BigInt` holding the `i64` `w`: `NEWBIGINT` and its payload stores.
fn boxed(rec: &mut Recorder, w: IrRef) -> RecResult<IrRef> {
    let ty = bigint_type(rec).ok_or(Abort("BigInt is not registered"))?;
    let class = rec.kobj(ty.value(access::runtime(rec)))?;
    let object = rec.emit(IrOp::NEWBIGINT, IrType::OBJ.guarded(), class.0, 0)?;
    let sign = sign_of(rec, w)?;
    for (field, word) in [(Field::IntLow, w), (Field::IntHigh, sign)] {
        let at = rec.emit(IrOp::FREF, IrType::PTR, object.0, field as u16)?;
        rec.emit(IrOp::FSTORE, IrType::NIL, at.0, word.0)?;
    }
    Ok(object)
}

/// `i64` `x ir y` with its overflow (and zero divisor, negative count) guard.
fn checked(rec: &mut Recorder, ir: IrOp, x: IrRef, y: IrRef) -> RecResult<IrRef> {
    rec.emit(ir, IrType::I64.guarded(), x.0, y.0)
}

/// `-x` of the `i64` `x`, guarded against overflow.
fn negated(rec: &mut Recorder, x: IrRef) -> RecResult<IrRef> {
    let zero = rec.ki64(0)?;
    checked(rec, IrOp::SUBOV, zero, x)
}

/// Guards that the `i64` `x` has the sign it has now (`negative`).
fn guard_sign(rec: &mut Recorder, x: IrRef, negative: bool) -> RecResult<()> {
    let zero = rec.ki64(0)?;
    rec.guard(if negative { IrOp::LT } else { IrOp::GE }, x, zero)
}

/// `R[dst] = x op y` for `op` in `JS_OP_ADD..=JS_OP_SHR` when both operands are `BigInt`s;
/// false, with nothing emitted, otherwise (the runtime decides).
pub(super) fn binary(
    rec: &mut Recorder,
    op: u32,
    x: Operand,
    y: Operand,
    dst: usize,
) -> RecResult<bool> {
    let (Some(bx), Some(by)) = (classify(rec, x.value(rec)), classify(rec, y.value(rec))) else {
        return Ok(false);
    };
    if !(JS_OP_ADD..=JS_OP_SHR).contains(&op) {
        return Ok(false);
    }
    if let (Big::Word(a), Big::Word(b)) = (bx, by)
        && let Some(r) = word_binary(rec, op, (x, a), (y, b))?
    {
        rec.set(dst, r);
        return Ok(true);
    }
    let (a, b) = (value(rec, x)?, value(rec, y)?);
    let op = rec.ki64(i64::from(op))?;
    let result = helpers::call(rec, bigints::JS_BIGINT_BINARY, &[a, b, op])?;
    let unbound = rec.kval(Value::UNBOUND)?;
    rec.guard(IrOp::NE, result, unbound)?;
    rec.set(dst, result);
    Ok(true)
}

/// The exact result of `a op b` when it is a word (and raises nothing).
fn exact(op: u32, a: i64, b: i64) -> Option<i64> {
    match op {
        JS_OP_ADD => a.checked_add(b),
        JS_OP_SUB => a.checked_sub(b),
        JS_OP_MUL => a.checked_mul(b),
        JS_OP_DIV => a.checked_div(b),
        JS_OP_MOD => a.checked_rem(b),
        JS_OP_POW => u32::try_from(b).ok().filter(|&e| e <= 64).and_then(|e| a.checked_pow(e)),
        JS_OP_BITAND => Some(a & b),
        JS_OP_BITOR => Some(a | b),
        JS_OP_BITXOR => Some(a ^ b),
        JS_OP_SHL => shifted(a, b),
        JS_OP_SHR => shifted(a, b.checked_neg()?),
        _ => None,
    }
}

/// `a` shifted left by `count` (right when negative) when the result is a word.
fn shifted(a: i64, count: i64) -> Option<i64> {
    if count >= 0 {
        let count = u32::try_from(count).ok().filter(|&c| c < 64)?;
        let r = a << count;
        (r >> count == a).then_some(r)
    } else {
        Some(a >> count.unsigned_abs().min(63))
    }
}

/// `x op y` of word-sized `BigInt`s whose values are `a` and `b` now, on `i64`; `None`
/// (nothing emitted) when the result is no word or the operation raises.
fn word_binary(
    rec: &mut Recorder,
    op: u32,
    (x, a): (Operand, i64),
    (y, b): (Operand, i64),
) -> RecResult<Option<IrRef>> {
    if exact(op, a, b).is_none() {
        return Ok(None);
    }
    let rx = word(rec, x, a)?;
    let ry = word(rec, y, b)?;
    let r = match op {
        JS_OP_ADD => checked(rec, IrOp::ADDOV, rx, ry)?,
        JS_OP_SUB => checked(rec, IrOp::SUBOV, rx, ry)?,
        JS_OP_MUL => checked(rec, IrOp::MULOV, rx, ry)?,
        JS_OP_DIV | JS_OP_MOD => truncated(rec, op == JS_OP_DIV, (rx, a), (ry, b))?,
        JS_OP_POW => {
            if y.constant.is_none() {
                let k = rec.ki64(b)?;
                rec.guard(IrOp::EQ, ry, k)?;
            }
            power(rec, rx, b.unsigned_abs())?
        }
        JS_OP_BITAND => rec.emit(IrOp::BAND, IrType::I64, rx.0, ry.0)?,
        JS_OP_BITOR => rec.emit(IrOp::BOR, IrType::I64, rx.0, ry.0)?,
        JS_OP_BITXOR => rec.emit(IrOp::BXOR, IrType::I64, rx.0, ry.0)?,
        _ => {
            // `PSHL`/`PSAR` fail on a negative count: a count of the other sign exits.
            let left = (op == JS_OP_SHL) == (b >= 0);
            let count = if b >= 0 {
                ry
            } else {
                let zero = rec.ki64(0)?;
                rec.guard(IrOp::LT, ry, zero)?;
                negated(rec, ry)?
            };
            checked(rec, if left { IrOp::PSHL } else { IrOp::PSAR }, rx, count)?
        }
    };
    boxed(rec, r).map(Some)
}

/// JS truncating `/` (`divide`) or `%` of the words `x` and `y` (values `a` and `b`, `b`
/// nonzero), with both signs guarded: floor and truncation agree when the operands have the
/// same sign; otherwise the negative divisor is negated for `%` (the remainder keeps the
/// dividend's sign) and the negative operand for `/` (the quotient of the magnitudes, negated).
fn truncated(
    rec: &mut Recorder,
    divide: bool,
    (x, a): (IrRef, i64),
    (y, b): (IrRef, i64),
) -> RecResult<IrRef> {
    guard_sign(rec, x, a < 0)?;
    let zero = rec.ki64(0)?;
    rec.guard(if b < 0 { IrOp::LT } else { IrOp::GT }, y, zero)?;
    let ir = if divide { IrOp::FLOORDIV } else { IrOp::MOD };
    if (a < 0) == (b < 0) {
        return checked(rec, ir, x, y);
    }
    if !divide {
        let y = negated(rec, y)?;
        return checked(rec, IrOp::MOD, x, y);
    }
    let (x, y) = if a < 0 {
        (negated(rec, x)?, y)
    } else {
        (x, negated(rec, y)?)
    };
    let quotient = checked(rec, IrOp::FLOORDIV, x, y)?;
    // A quotient of two nonnegative words negates without overflow.
    rec.emit(IrOp::SUB, IrType::I64, zero.0, quotient.0)
}

/// `x ** e` of the word `x` by repeated squaring, each product guarded against overflow.
fn power(rec: &mut Recorder, x: IrRef, mut e: u64) -> RecResult<IrRef> {
    if e == 0 {
        return rec.ki64(1);
    }
    let mut result: Option<IrRef> = None;
    let mut base = x;
    loop {
        if e & 1 == 1 {
            result = Some(match result {
                None => base,
                Some(r) => checked(rec, IrOp::MULOV, r, base)?,
            });
        }
        e >>= 1;
        if e == 0 {
            break;
        }
        base = checked(rec, IrOp::MULOV, base, base)?;
    }
    result.ok_or(Abort("empty power"))
}

/// `R[dst] = op source` for `-`, `~`, `++`, `--` and `ToNumeric` of a `BigInt`; false, with
/// nothing emitted, for another operand or operator.
pub(super) fn unary(rec: &mut Recorder, op: u32, source: Operand, dst: usize) -> RecResult<bool> {
    let Some(big) = classify(rec, source.value(rec)) else {
        return Ok(false);
    };
    match op {
        JS_UNARY_NEG | JS_UNARY_BITNOT | JS_UNARY_INC | JS_UNARY_DEC => {}
        JS_UNARY_TONUMERIC => {
            let r = object(rec, source)?;
            rec.set(dst, r);
            return Ok(true);
        }
        _ => return Ok(false),
    }
    if let Big::Word(a) = big {
        let exact = match op {
            JS_UNARY_NEG => a.checked_neg(),
            JS_UNARY_BITNOT => Some(!a),
            JS_UNARY_INC => a.checked_add(1),
            _ => a.checked_sub(1),
        };
        if exact.is_some() {
            let x = word(rec, source, a)?;
            let r = match op {
                JS_UNARY_NEG => negated(rec, x)?,
                JS_UNARY_BITNOT => rec.emit(IrOp::BNOT, IrType::I64, x.0, 0)?,
                _ => {
                    let one = rec.ki64(1)?;
                    let ir = if op == JS_UNARY_INC { IrOp::ADDOV } else { IrOp::SUBOV };
                    checked(rec, ir, x, one)?
                }
            };
            let r = boxed(rec, r)?;
            rec.set(dst, r);
            return Ok(true);
        }
    }
    let a = value(rec, source)?;
    let op = rec.ki64(i64::from(op))?;
    let result = helpers::call(rec, bigints::JS_BIGINT_UNARY, &[a, op])?;
    let unbound = rec.kval(Value::UNBOUND)?;
    rec.guard(IrOp::NE, result, unbound)?;
    rec.set(dst, result);
    Ok(true)
}

/// The comparison `op` (`JS_OP_SEQ..=JS_OP_GE`) of two `BigInt`s prepared for
/// `guard_compare`: two words as `Numeric` `i64`s, else the pure `js_bigint_compare` helper's
/// `True`/`False` against `True` (`==` for every equality operator: `Identity` negates).
/// `None`, with nothing emitted, unless both operands are `BigInt`s.
pub(super) fn compare(
    rec: &mut Recorder,
    op: u32,
    x: Operand,
    y: Operand,
) -> RecResult<Option<Scratch>> {
    let (Some(bx), Some(by)) = (classify(rec, x.value(rec)), classify(rec, y.value(rec))) else {
        return Ok(None);
    };
    if let (Big::Word(a), Big::Word(b)) = (bx, by) {
        return Ok(Some(Scratch {
            x: word(rec, x, a)?,
            y: word(rec, y, b)?,
            mode: Mode::Numeric { flt: false },
        }));
    }
    let rich = match op {
        JS_OP_LT => RichOp::Lt,
        JS_OP_LE => RichOp::Le,
        JS_OP_GT => RichOp::Gt,
        JS_OP_GE => RichOp::Ge,
        _ => RichOp::Eq,
    };
    let index = helpers::RICH_OPS
        .iter()
        .position(|&candidate| candidate == rich)
        .ok_or(Abort("comparison without a helper index"))?;
    let index = helpers::ir_ok(rec.ir().k32(IrType::I32, index as u32))?;
    let (a, b) = (value(rec, x)?, value(rec, y)?);
    let result = helpers::call(rec, bigints::JS_BIGINT_COMPARE, &[a, b, index])?;
    let unbound = rec.kval(Value::UNBOUND)?;
    rec.guard(IrOp::NE, result, unbound)?;
    Ok(Some(Scratch {
        x: result,
        y: rec.kval(Value::TRUE)?,
        mode: Mode::Identity,
    }))
}

/// The truth test of the word-sized `BigInt` in `slot` (`0n` is false) as a `Test` of its
/// `i64` against 0; `None`, with nothing emitted, for any other value.
pub(super) fn truth(rec: &mut Recorder, slot: usize) -> RecResult<Option<Scratch>> {
    let Some(Big::Word(n)) = classify(rec, rec.value(slot)) else {
        return Ok(None);
    };
    Ok(Some(Scratch {
        x: word(rec, Operand::reg(slot), n)?,
        y: rec.ki64(0)?,
        mode: Mode::Test,
    }))
}
