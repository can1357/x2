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
//! Operands or results beyond a word at record time go through the helpers on the boxed,
//! type-guarded values (`js_bigint_binary`, which takes the integer kernel's operator and
//! checks nothing but that operator's `RangeError`s; `js_bigint_unary`; the pure
//! `js_bigint_compare`). A comparison with a constant zero and a truth test read the sign
//! straight from the object in any inline form ([`signum`]), so a value that changes form
//! takes no exit.
//! `>>>`, unary `+` and a `BigInt` mixed with another type throw `TypeError`s: the runtime
//! decides those (`CALLG`).

use abi::{Kind, Op, Value};
use compiler::opflags::{
    JS_OP_ADD, JS_OP_BITAND, JS_OP_BITOR, JS_OP_BITXOR, JS_OP_DIV, JS_OP_ANE, JS_OP_AEQ, JS_OP_SEQ, JS_OP_SNE,
    JS_BR_CMP_SENSE_BIT, JS_OP_GE, JS_OP_GT, JS_OP_LE, JS_OP_LT, JS_OP_MOD, JS_OP_MUL, JS_OP_POW,
    JS_OP_SHL, JS_OP_SHR, JS_OP_SUB, JS_UNARY_BITNOT,
    JS_UNARY_DEC, JS_UNARY_INC, JS_UNARY_NEG, JS_UNARY_TONUMERIC,
};
use objects::{Gc, Type};
use vm::js_runtime;

use super::{Operand, vm};
use crate::helpers;
use crate::ir::field::Field;
use crate::ir::ops::conv_mode;
use crate::ir::{IrOp, IrRef, IrType};
use crate::record::{Abort, Group, Insn, Mode, RecResult, Recorder, Scratch, access, case_eq, decode};

/// A `BigInt` value as the recorder lowers it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::record) enum Big {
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
pub(in crate::record) fn classify(rec: &Recorder, value: Value) -> Option<Big> {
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
    access::guard_type_is(rec, r, ty)
}

/// A literal, including a preceding `LOAD_CONST` staged in a register.
fn constant(rec: &Recorder, operand: Operand) -> Option<Value> {
    operand.constant.or_else(|| {
        let r = rec.peek(operand.slot)?;
        rec.ir.const_bits(r).map(Value::from_bits)
    })
}

/// A successful allocating BigInt helper returns only a BigInt; its ERRCHK already
/// dealt with failure. That proof follows the SSA ref even through register moves.
fn bigint_result(rec: &Recorder, r: IrRef) -> bool {
    let ins = rec.ir.ins(r);
    ins.op() == IrOp::CALLA
        && ((helpers::bigint::ADD.0..=helpers::bigint::ADD_IF_NEGATIVE.0).contains(&ins.op2)
            || [helpers::JS_BIGINT_BINARY, helpers::JS_BIGINT_UNARY, helpers::JS_BIGINT_MULMOD]
                .iter().any(|id| id.0 == ins.op2))
}

/// The `BigInt` operand as a typed `obj`, its type guarded (a constant as it is).
fn object(rec: &mut Recorder, operand: Operand) -> RecResult<IrRef> {
    let r = operand.load(rec)?;
    let ins = rec.ir.ins(r);
    if !r.is_const() && !(ins.op() == IrOp::UNBOX && bigint_result(rec, ins.ref1())) {
        guard_class(rec, r)?;
    }
    Ok(r)
}

/// The `BigInt` operand as a `val` for a helper, its type guarded (the helpers take only
/// `BigInt`s).
fn value(rec: &mut Recorder, operand: Operand) -> RecResult<IrRef> {
    if operand.constant.is_none()
        && let Some(r) = rec.peek(operand.slot)
        && bigint_result(rec, r)
    {
        return Ok(r);
    }
    let r = object(rec, operand)?;
    rec.boxed(r)
}

/// The `BigInt` in register `slot` (the caller checked its value with [`classify`]) as a
/// `val`, its type guarded: the result of `BigInt(x)`, which returns a `BigInt` `x` itself.
pub(in crate::record) fn identity_operand(rec: &mut Recorder, slot: usize) -> RecResult<IrRef> {
    value(rec, Operand::reg(slot))
}

/// The word-sized `BigInt` operand whose value is `n` now as an `i64`.
fn word(rec: &mut Recorder, operand: Operand, n: i64) -> RecResult<IrRef> {
    if constant(rec, operand).is_some_and(|v| classify(rec, v) == Some(Big::Word(n))) {
        return rec.ki64(n);
    }
    let r = object(rec, operand)?;
    unbox(rec, r)
}

/// The word-sized `BigInt` in register `slot`, whose value is `n` now ([`classify`]), as an
/// `i64`: its class guarded and its payload unboxed.
pub(in crate::record) fn word_operand(rec: &mut Recorder, slot: usize, n: i64) -> RecResult<IrRef> {
    word(rec, Operand::reg(slot), n)
}

/// Whether `BigInt(value)` of the Number `value` is a word-sized BigInt [`from_number`] makes:
/// an immediate int, or an integral float (`-0` included) in the immediate range.
pub(in crate::record) fn number_fits(value: Value) -> bool {
    if value.is_int() {
        return true;
    }
    if !value.is_float() {
        return false;
    }
    let number = value.as_f64();
    // `as` saturates and turns NaN into 0: the round trip holds for integral values only.
    let int = number as i64;
    int as f64 == number && Value::int(int).is_some()
}

/// `BigInt(n)` of the Number in register `slot`, which [`number_fits`] now: a new `BigInt`.
/// A float is guarded integral and in the immediate range (`CONV flt→int`); another value
/// leaves the trace before the call, which throws a `RangeError` or converts a wider value.
pub(in crate::record) fn from_number(rec: &mut Recorder, slot: usize) -> RecResult<IrRef> {
    let r = rec.get(slot)?;
    let int = match rec.ir.ty(r).base() {
        IrType::INT => r,
        IrType::FLT => rec.emit(IrOp::CONV, IrType::INT.guarded(), r.0, conv_mode(IrType::FLT, IrType::INT))?,
        _ => return Err(Abort("BigInt of a Number in another representation")),
    };
    let word = access::widen(rec, int)?;
    boxed(rec, word)
}

/// The `i64` value of the heap ref `r`, which may be any object (a key read from a table):
/// guards that it is a word-sized `BigInt`.
pub(in crate::record) fn stored_word(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    guard_class(rec, r)?;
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
    insn: &Insn,
    op: u32,
    x: Operand,
    y: Operand,
) -> RecResult<bool> {
    let dst = insn.a;
    if !(JS_OP_ADD..=JS_OP_SHR).contains(&op) {
        return Ok(false);
    }
    let (Some(bx), Some(by)) = (classify(rec, x.value(rec)), classify(rec, y.value(rec))) else {
        return Ok(false);
    };
    if op == JS_OP_MOD && rec.product_mod.is_some()
        && consume_product(rec, insn, y)?
    {
        return Ok(true);
    }
    if let (Big::Word(a), Big::Word(b)) = (bx, by)
        && let Some(r) = word_binary(rec, op, (x, a), (y, b))?
    {
        rec.set(dst, r);
        return Ok(true);
    }
    let a = value(rec, x)?;
    let square = op == JS_OP_POW && constant(rec, y).is_some() && by == Big::Word(2);
    let b = if square { a } else { value(rec, y)? };
    if (op == JS_OP_MUL || square)
        && objects::numeric::inline_product_fits(x.value(rec), if square { x } else { y }.value(rec))
    {
        register_product(rec, insn, a, b);
    }
    use helpers::bigint as fast;
    let result = match op {
        JS_OP_ADD => helpers::call(rec, fast::ADD, &[a, b])?,
        JS_OP_SUB => helpers::call(rec, fast::SUB, &[a, b])?,
        JS_OP_MUL => helpers::call(rec, fast::MUL, &[a, b])?,
        JS_OP_MOD => helpers::call(rec, fast::MOD, &[a, b])?,
        _ if square => helpers::call(rec, fast::SQUARE, &[a])?,
        _ => {
            let kernel = js_runtime::js_bigint_binop(op).ok_or(Abort("BigInt operator without a kernel"))?;
            let op = access::binop_index(rec, kernel)?;
            helpers::call(rec, helpers::JS_BIGINT_BINARY, &[a, b, op])?
        }
    };
    let width = |v: Value| objects::int::js_object(v).map_or(0, |_| objects::int::magnitude_bits(v));
    rec.int_widths.push((result, width(x.value(rec)).max(width(y.value(rec)))));
    rec.set(dst, result);
    Ok(true)
}

/// A temporary product followed by `%` with an optional load of its divisor (JS BigInts,
/// and Python ints in `record::arith`, which never load a cell).
pub(in crate::record) struct ProductMod {
    pub(in crate::record) group: Group,
    pub(in crate::record) factors: [IrRef; 2],
    pub(in crate::record) cell: Option<usize>,
    pub(in crate::record) consumer: u32,
    pub(in crate::record) count: u32,
    pub(in crate::record) callgs: u32,
}

fn register_product(rec: &mut Recorder, producer: &Insn, a: IrRef, b: IrRef) {
    if !rec.frames.is_empty() || rec.elided.is_some() || rec.snap_override.is_some()
        || access::runtime(rec).heap().alloc_observed()
    {
        return;
    }
    let Some(next) = decode(rec.code(), producer.next) else { return };
    let (consumer, cell, distance) = if next.op == Op::LOAD_CELL {
        let Some(op) = decode(rec.code(), next.next) else { return };
        let index = next.d as usize;
        if next.a == producer.a || op.op != Op::JS_BINOP || op.c != next.a
            || !rec.code().cells().get(index).is_some_and(|d| matches!(d.source,
                compiler::CellSource::Slot(_) | compiler::CellSource::Closure(_) | compiler::CellSource::Value(_)))
        {
            return;
        }
        (op, Some(index), 2)
    } else {
        (next, None, 1)
    };
    if !matches!(consumer.op, Op::JS_BINOP | Op::JS_BINOP_K) || consumer.x != JS_OP_MOD
        || consumer.b != producer.a || (consumer.op == Op::JS_BINOP && consumer.c == producer.a)
        || !case_eq::writes_die(rec, &consumer, Some(consumer.a), None,
            &[producer.a, if cell.is_some() { next.a } else { producer.a }])
    {
        return;
    }
    rec.product_mod = Some(ProductMod {
        group: Group { start: rec.ir.nins(), slots: rec.slots.clone(), pc: producer.pc },
        factors: [a, b], cell, consumer: consumer.pc, count: rec.count + distance, callgs: rec.callgs,
    });
}

fn consume_product(rec: &mut Recorder, insn: &Insn, modulus: Operand) -> RecResult<bool> {
    let Some(plan) = rec.product_mod.take() else { return Ok(false) };
    let m = modulus.value(rec);
    if rec.count != plan.count || rec.callgs != plan.callgs || insn.pc != plan.consumer
        || !rec.frames.is_empty() || classify(rec, m) == Some(Big::Word(0))
        || objects::int::js_object(m).is_none_or(|obj| obj.header().aux() == objects::int::WIDE)
    {
        return Ok(false);
    }
    case_eq::restart(rec, plan.group);
    helpers::guard_unobserved_allocs(rec)?;
    let divisor = if let Some(index) = plan.cell {
        let obj = access::captured_operand(rec, index, IrType::OBJ)?;
        guard_class(rec, obj)?;
        rec.boxed(obj)?
    } else {
        value(rec, modulus)?
    };
    let [a, b] = plan.factors;
    let result = helpers::call(rec, helpers::JS_BIGINT_MULMOD, &[a, b, divisor])?;
    let missing = rec.kval(Value::MISSING)?;
    rec.guard(IrOp::NE, result, missing)?;
    rec.pc = insn.pc;
    rec.needsnap = true;
    rec.set(insn.a, result);
    Ok(true)
}

/// The sign of the `BigInt` `r` (type guarded) as an `i64` -1, 0 or 1, read from the
/// object in either inline form; an arbitrary-precision payload (beyond
/// `objects::int::MEDIUM_LIMBS` limbs) exits.
///
/// With header `aux` 0 the payload is an `i128` (low word, then high): its sign is the high
/// word's, else whether any bit is set. Otherwise `aux` is the limb count with the sign in
/// bit 31, and the value is never zero. The two are combined without a branch, by a mask
/// that is all ones when `aux` is nonzero.
fn signum(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, r.0, Field::HdrAux as u16)?;
    let wide = access::k32(rec, objects::int::WIDE)?;
    rec.guard(IrOp::NE, aux, wide)?;
    let aux = super::conv(rec, aux, IrType::U32, IrType::I64)?;
    let low = rec.emit(IrOp::FLOAD, IrType::I64, r.0, Field::IntLow as u16)?;
    let high = rec.emit(IrOp::FLOAD, IrType::I64, r.0, Field::IntHigh as u16)?;
    let any = rec.emit(IrOp::BOR, IrType::I64, low.0, high.0)?;
    let nonzero = is_nonzero(rec, any)?;
    let high_sign = sign_of(rec, high)?;
    let inline = rec.emit(IrOp::BOR, IrType::I64, high_sign.0, nonzero.0)?;
    let k32 = rec.ki64(32)?;
    let sign_bit = rec.emit(IrOp::BSHL, IrType::I64, aux.0, k32.0)?;
    let one = rec.ki64(1)?;
    let limbs_sign = sign_of(rec, sign_bit)?;
    let limbs = rec.emit(IrOp::BOR, IrType::I64, limbs_sign.0, one.0)?;
    let is_limbs = is_nonzero(rec, aux)?;
    let zero = rec.ki64(0)?;
    let mask = rec.emit(IrOp::SUB, IrType::I64, zero.0, is_limbs.0)?;
    let from_limbs = rec.emit(IrOp::BAND, IrType::I64, limbs.0, mask.0)?;
    let keep = rec.emit(IrOp::BNOT, IrType::I64, mask.0, 0)?;
    let from_inline = rec.emit(IrOp::BAND, IrType::I64, inline.0, keep.0)?;
    rec.emit(IrOp::BOR, IrType::I64, from_limbs.0, from_inline.0)
}

/// 1 when the `i64` `w` is nonzero, else 0: the top bit of `w | -w`.
fn is_nonzero(rec: &mut Recorder, w: IrRef) -> RecResult<IrRef> {
    let zero = rec.ki64(0)?;
    let negated = rec.emit(IrOp::SUB, IrType::I64, zero.0, w.0)?;
    let either = rec.emit(IrOp::BOR, IrType::I64, w.0, negated.0)?;
    let count = rec.ki64(63)?;
    rec.emit(IrOp::BSHR, IrType::I64, either.0, count.0)
}

/// Whether `operand` is the constant zero for a numeric comparison with a `BigInt` (`op`):
/// `0n`, or the Number `0` for every operator but the strict (in)equalities, which a
/// `BigInt` never satisfies against a Number.
fn constant_zero(rec: &Recorder, op: u32, operand: Operand) -> bool {
    let Some(value) = constant(rec, operand) else { return false };
    if classify(rec, value) == Some(Big::Word(0)) {
        return true;
    }
    !matches!(op, JS_OP_SEQ | JS_OP_SNE)
        && ((value.is_int() && value.as_int() == 0) || (value.is_float() && value.as_f64() == 0.0))
}

/// A sign comparison followed by a one-instruction diamond that writes the same
/// register on both paths: `r` when nonnegative, `r + b` otherwise (in either order).
/// The normal branch guard stays installed until the recorder enters an arm, so a
/// trace ending at the intervening boundary still represents its observed path.
pub(in crate::record) struct SignAdjust {
    group: Group,
    code: Gc<::vm::code::Code>,
    base: usize,
    count: u32,
    arms: [u32; 2],
    r: usize,
    b: usize,
}

/// Register only when the arm continuations are the same join (possibly through
/// a jump), or each immediately returns the same result register. No computation
/// or effect other than the guarded primitive BigInt addition may differ.
pub(super) fn sign_adjust(
    rec: &mut Recorder, insn: &Insn, op: u32, x: Operand, y: Operand,
) {
    let (r, holds_if_negative) = if x.constant.is_none()
        && matches!(op, JS_OP_LT | JS_OP_GE) && constant_zero(rec, op, y)
    {
        (x.slot, op == JS_OP_LT)
    } else if y.constant.is_none()
        && matches!(op, JS_OP_GT | JS_OP_LE) && constant_zero(rec, op, x)
    {
        (y.slot, op == JS_OP_GT)
    } else {
        return;
    };
    let Some(r_size) = classify(rec, rec.value(r)) else { return };
    let branch_if_negative = holds_if_negative == (insn.c as u32 & JS_BR_CMP_SENSE_BIT != 0);
    let (add, keep) = if branch_if_negative {
        (insn.target(), insn.next)
    } else {
        (insn.next, insn.target())
    };
    let code = rec.code();
    let (Some(add), Some(keep)) = (decode(code, add), decode(code, keep)) else { return };
    if add.op != Op::JS_BINOP || add.x != JS_OP_ADD || keep.op != Op::MOVE
        || keep.d as usize != r || add.a != keep.a
    {
        return;
    }
    let b = if add.b == r { add.c } else if add.c == r { add.b } else { return };
    let Some(b_size) = classify(rec, rec.value(b)) else { return };
    if matches!((r_size, b_size), (Big::Word(_), Big::Word(_))) {
        return; // Leave sinkable word arithmetic alone.
    }
    let (Some(a), Some(k)) = (decode(code, add.next), decode(code, keep.next)) else { return };
    let continuation = |i: Insn| if i.op == Op::JMP { i.target() } else { i.pc };
    if !(a.op == Op::RETURN && k.op == Op::RETURN && a.a == add.a && k.a == keep.a)
        && continuation(a) != continuation(k)
    {
        return;
    }
    if rec.elided.is_some() || rec.run.is_some() || rec.snap_override.is_some()
        || rec.frames.iter().any(|f| !f.plain_return() || f.generator.is_some())
        || access::runtime(rec).heap().alloc_observed()
    {
        return;
    }
    rec.sign_adjust = Some(SignAdjust {
        group: Group { start: rec.ir.nins(), slots: rec.slots.clone(), pc: insn.pc },
        code, base: rec.baseslot, count: rec.count + 1, arms: [add.pc, keep.pc], r, b,
    });
}

impl SignAdjust {
    pub(in crate::record) fn consume(self, rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
        if rec.count != self.count || rec.code() != self.code || rec.baseslot != self.base
            || !self.arms.contains(&insn.pc)
        {
            return Ok(false);
        }
        case_eq::restart(rec, self.group);
        helpers::guard_unobserved_allocs(rec)?;
        let r = value(rec, Operand::reg(self.r))?;
        let b = value(rec, Operand::reg(self.b))?;
        // No addition or allocation on the keep arm. A type change or allocation
        // failure retries the branch, including any conversion/exception at the ADD.
        let result = helpers::call(rec, helpers::bigint::ADD_IF_NEGATIVE, &[r, b])?;
        let missing = rec.kval(Value::MISSING)?;
        rec.guard(IrOp::NE, result, missing)?;
        rec.set(insn.a, result);
        rec.pc = insn.pc;
        rec.needsnap = true;
        Ok(true)
    }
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
    // A power-of-two divisor can come from a closure or local, not just a literal.
    // Pin its value, not the identity of its box. JS keeps the dividend's sign.
    if !divide && b.unsigned_abs().is_power_of_two() {
        let divisor = rec.ki64(b)?;
        rec.guard(IrOp::EQ, y, divisor)?;
        let mask = rec.ki64((b.unsigned_abs() - 1) as i64)?;
        if a >= 0 {
            return rec.emit(IrOp::BAND, IrType::I64, x.0, mask.0);
        }
        // Negation is unsigned here, so i64::MIN also yields its exact residue.
        let abs = rec.emit(IrOp::SUB, IrType::I64, zero.0, x.0)?;
        let rem = rec.emit(IrOp::BAND, IrType::I64, abs.0, mask.0)?;
        return rec.emit(IrOp::SUB, IrType::I64, zero.0, rem.0);
    }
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
    let op = helpers::ir_ok(rec.ir().k32(IrType::I32, op))?;
    let result = helpers::call(rec, helpers::JS_BIGINT_UNARY, &[a, op])?;
    rec.set(dst, result);
    Ok(true)
}

/// Prepare the comparison of a BigInt with a BigInt, Number or boolean. Two words compare
/// directly; other supported pairs use the pure helper with an unnegated equality selector.
pub(super) fn compare(
    rec: &mut Recorder,
    op: u32,
    x: Operand,
    y: Operand,
) -> RecResult<Option<Scratch>> {
    let (vx, vy) = (x.value(rec), y.value(rec));
    let (bx, by) = (classify(rec, vx), classify(rec, vy));
    // Against a constant zero only the sign matters, in whatever form the BigInt is now.
    if bx.is_some() && constant_zero(rec, op, y)
        && objects::int::js_object(vx).is_some_and(|obj| obj.header().aux() != objects::int::WIDE)
    {
        let r = object(rec, x)?;
        return Ok(Some(Scratch { x: signum(rec, r)?, y: rec.ki64(0)?, mode: Mode::Numeric { flt: false } }));
    }
    if by.is_some() && constant_zero(rec, op, x)
        && objects::int::js_object(vy).is_some_and(|obj| obj.header().aux() != objects::int::WIDE)
    {
        let r = object(rec, y)?;
        return Ok(Some(Scratch { x: rec.ki64(0)?, y: signum(rec, r)?, mode: Mode::Numeric { flt: false } }));
    }
    if let (Some(Big::Word(a)), Some(Big::Word(b))) = (bx, by) {
        return Ok(Some(Scratch {
            x: word(rec, x, a)?,
            y: word(rec, y, b)?,
            mode: Mode::Numeric { flt: false },
        }));
    }
    if (bx.is_none() && by.is_none())
        || (bx.is_none() && !(super::number(vx) || vx.is_bool()))
        || (by.is_none() && !(super::number(vy) || vy.is_bool()))
    {
        return Ok(None);
    }
    let mut operand = |source: Operand, bigint: Option<Big>| {
        if bigint.is_some() {
            return value(rec, source);
        }
        let r = source.load(rec)?;
        rec.boxed(r)
    };
    let (a, b) = (operand(x, bx)?, operand(y, by)?);
    let op = match op { JS_OP_SNE => JS_OP_SEQ, JS_OP_ANE => JS_OP_AEQ, _ => op };
    let op = helpers::ir_ok(rec.ir().k32(IrType::I32, op))?;
    let result = helpers::call(rec, helpers::JS_BIGINT_COMPARE, &[a, b, op])?;
    Ok(Some(Scratch {
        x: result,
        y: rec.kval(Value::TRUE)?,
        mode: Mode::Identity,
    }))
}

/// Tests a `BigInt` against zero, inline for a word and through the pure helper otherwise.
pub(super) fn truth(rec: &mut Recorder, slot: usize) -> RecResult<Option<Scratch>> {
    let Some(big) = classify(rec, rec.value(slot)) else {
        return Ok(None);
    };
    let operand = Operand::reg(slot);
    if let Big::Word(n) = big {
        return Ok(Some(Scratch {
            x: word(rec, operand, n)?,
            y: rec.ki64(0)?,
            mode: Mode::Test,
        }));
    }
    let r = object(rec, operand)?;
    Ok(Some(Scratch {
        x: signum(rec, r)?,
        y: rec.ki64(0)?,
        mode: Mode::Test,
    }))
}
