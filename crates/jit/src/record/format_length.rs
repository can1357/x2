//! Specialize a completed loop's nonescaping `str_plan` for length or a native sink.
//! Keep a snapshot-only recipe for its exact string so an exit can recover every alias.
//! Incomplete traces retain the real calls.

use abi::{Kind, Value};
use objects::Gc;
use objects::format::LengthShape;
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};

use super::{RecResult, Recorder};
use crate::helpers;
use crate::ir::ops::{XLOAD_READONLY, XLOAD_VOLATILE, conv_mode};
use crate::ir::{CallId, Effects, Field, IrBuf, IrIns, IrOp, IrRef, IrType, Operand};

/// The plan tuple is a recorder-rooted constant. Reject unsupported words now, rather
/// than compiling a loop that exits on every float, conversion, or integer-as-float.
fn supported(ir: &IrBuf, chain: IrRef) -> Option<()> {
    let [plan, args @ ..] = crate::ir::sunk::format_args(ir, chain)?;
    let plan = Gc::<Tuple>::exact(Value::from_bits(ir.const_bits(plan)?))?;
    let mut args = args.iter();
    let items = tuple::as_slice(&plan);
    let mut items = items[usize::from(js_items(items))..].iter().copied();
    while let Some(item) = items.next() {
        if Gc::<Str>::exact(item).is_some() {
            continue;
        }
        let expected = if item.is_none() {
            Kind::Str
        } else {
            let low = items.next()?;
            if !item.is_int() || !low.is_int() {
                return None;
            }
            let word = ((item.as_int() as u64) << 32) | (low.as_int() as u64 & 0xffff_ffff);
            objects::format::length_kind(word)?
        };
        if ir.ty(*args.next()?).kind() != Some(expected) {
            return None;
        }
    }
    Some(())
}

/// Whether `ins` is `len()` of a str (`FLOAD str.length` of its operand).
fn is_length(ins: IrIns) -> bool {
    ins.op() == IrOp::FLOAD && ins.op2 == Field::StrLength as u16
}

fn is_js_length(ins: IrIns) -> bool {
    ins.op() == IrOp::CALLN && ins.op2 == helpers::members::JS_UTF16_LEN.0
}

fn js_items(items: &[Value]) -> bool {
    items.first().is_some_and(|v| v.is_undefined())
}

/// A template plan tagged for JS UTF-16 length and reconstruction.
pub(super) fn is_js_plan(ir: &IrBuf, text: IrRef) -> bool {
    let Some(call) = plan_source(ir, text) else { return false };
    let Some([plan, ..]) = crate::ir::sunk::format_args(ir, ir.ins(call).ref1()) else { return false };
    ir.const_bits(plan)
        .and_then(|bits| Gc::<Tuple>::exact(Value::from_bits(bits)))
        .is_some_and(|items| js_items(tuple::as_slice(&items)))
}

fn uses(ins: IrIns, r: IrRef) -> bool {
    let info = ins.op().info();
    (info.op1 == Operand::Ref && ins.ref1() == r) || (info.op2 == Operand::Ref && ins.ref2() == r)
}

fn plan_source(ir: &IrBuf, text: IrRef) -> Option<IrRef> {
    let unbox = ir.get(text)?;
    if unbox.op() != IrOp::UNBOX || unbox.t.base() != IrType::STR {
        return None;
    }
    let call = unbox.ref1();
    let build = ir.ins(call);
    (build.op() == IrOp::CALLA && build.op2 == helpers::STR_PLAN.0).then_some(call)
}

pub(super) fn is_plan_string(ir: &IrBuf, text: IrRef) -> bool {
    !is_js_plan(ir, text) && plan_source(ir, text).and_then(|call| sink_args(ir, call)).is_some()
}

/// The bit [`DIGITS`] sums carry an immediate int's digit count into.
const DIGIT_SHIFT: u32 = 56;
const _: () = assert!(Value::INT_MIN.unsigned_abs() < 1 << DIGIT_SHIFT);

/// For each leading-zero count `z` of a magnitude `m` below `2**DIGIT_SHIFT`, the word whose
/// sum with `m`, shifted right by [`DIGIT_SHIFT`], is `m`'s digit count in `radix`: the
/// count of the least magnitude with `z` leading zeros, plus a carry once `m` reaches the
/// next power of `radix` (Lemire's digit count).
const fn digit_table(radix: u64) -> [u64; 65] {
    // Zero (64 leading zeros) has one digit.
    let mut table = [1 << DIGIT_SHIFT; 65];
    let mut zeros = 0;
    while zeros < 64 {
        let least = 1_u128 << (63 - zeros);
        let (mut digits, mut power) = (1_u64, radix as u128);
        while power <= least {
            digits += 1;
            power *= radix as u128;
        }
        table[zeros] = digits << DIGIT_SHIFT;
        if power < least << 1 && power <= 1 << DIGIT_SHIFT {
            table[zeros] += (1 << DIGIT_SHIFT) - power as u64;
        }
        zeros += 1;
    }
    table
}

/// [`digit_table`] for the radices of [`LengthShape::radix`]: 10, 16, 8, 2.
static DIGITS: [[u64; 65]; 4] = [
    digit_table(10),
    digit_table(16),
    digit_table(8),
    digit_table(2),
];

/// One field of a plan [`inline_length`] measures.
enum Measured {
    /// An exact str copied whole.
    Text(IrRef),
    /// An exact str or immediate int formatted by a word of this shape.
    Shaped(IrRef, LengthShape),
}

/// The length of the immediate int `field` formatted by `shape` (ungrouped): a table load
/// indexed by the magnitude's leading zeros gives its digits, plus its sign and prefix.
fn int_length(rec: &mut Recorder, field: IrRef, shape: LengthShape) -> RecResult<IrRef> {
    let table = match shape.radix {
        10 => &DIGITS[0],
        16 => &DIGITS[1],
        8 => &DIGITS[2],
        _ => &DIGITS[3],
    };
    let number = rec.emit(
        IrOp::CONV,
        IrType::I64,
        field.0,
        conv_mode(IrType::INT, IrType::I64),
    )?;
    let magnitude = rec.emit(IrOp::ABS, IrType::I64, number.0, 0)?;
    let zeros = rec.emit(IrOp::CLZ, IrType::I64, magnitude.0, 64)?;
    let base = super::access::kptr(rec, table.as_ptr().addr())?;
    let at = super::access::aref(rec, base, zeros)?;
    let entry = rec.emit(IrOp::XLOAD, IrType::I64, at.0, 3 | XLOAD_READONLY)?;
    let sum = rec.emit(IrOp::ADD, IrType::I64, magnitude.0, entry.0)?;
    let shift = rec.ki64(i64::from(DIGIT_SHIFT))?;
    let mut length = rec.emit(IrOp::BSHR, IrType::I64, sum.0, shift.0)?;
    if !shape.sign {
        // A negative number's sign: its top bit.
        let top = rec.ki64(63)?;
        let negative = rec.emit(IrOp::BSHR, IrType::I64, number.0, top.0)?;
        length = rec.emit(IrOp::ADD, IrType::I64, length.0, negative.0)?;
    }
    let head = usize::from(shape.sign) + shape.prefix;
    if head != 0 {
        let head = rec.ki64(head as i64)?;
        length = rec.emit(IrOp::ADD, IrType::I64, length.0, head.0)?;
    }
    Ok(length)
}

/// The length of the `str_plan` text `text` computed inline, when its plan holds constant
/// strs, str fields, and format words for exact strs or ungrouped immediate ints: the
/// constants' total plus each field's `str.length` or digit count, padded to its width,
/// with no call, so that `specialize` can sink the text if nothing else reads it. `None`
/// for any other plan, whose length only the plan's length helper counts.
///
/// # Errors
/// The trace is full.
pub(super) fn inline_length(rec: &mut Recorder, text: IrRef) -> RecResult<Option<IrRef>> {
    let ir = rec.ir();
    let Some(call) = plan_source(ir, text) else {
        return Ok(None);
    };
    let chain = ir.ins(call).ref1();
    let Some([plan, p0, p1, p2, p3]) = crate::ir::sunk::format_args(ir, chain) else {
        return Ok(None);
    };
    let Some(items) = ir
        .const_bits(plan)
        .and_then(|bits| Gc::<Tuple>::exact(Value::from_bits(bits)))
    else {
        return Ok(None);
    };
    let mut args = [p0, p1, p2, p3].into_iter();
    let mut constant = 0_usize;
    let mut fields = Vec::with_capacity(4);
    let mut items = tuple::as_slice(&items).iter().copied();
    while let Some(item) = items.next() {
        if let Some(part) = Gc::<Str>::exact(item) {
            constant += string::len(part);
            continue;
        }
        let Some(field) = args.next() else {
            return Ok(None);
        };
        if item.is_none() {
            fields.push(Measured::Text(field));
            continue;
        }
        let Some(low) = items.next() else {
            return Ok(None);
        };
        if !item.is_int() || !low.is_int() {
            return Ok(None);
        }
        let word = ((item.as_int() as u64) << 32) | (low.as_int() as u64 & 0xffff_ffff);
        let Some(shape) = objects::format::length_shape(word) else {
            return Ok(None);
        };
        let base = match shape.kind {
            Kind::Str => IrType::STR,
            _ if shape.grouped => return Ok(None),
            _ => IrType::INT,
        };
        if rec.ir().ty(field).base() != base {
            return Ok(None);
        }
        fields.push(Measured::Shaped(field, shape));
    }
    let Ok(constant) = i64::try_from(constant) else {
        return Ok(None);
    };
    let mut length = rec.ki64(constant)?;
    for field in fields {
        let n = match field {
            Measured::Text(field) => {
                let field = super::join::contents(rec, field);
                rec.emit(IrOp::FLOAD, IrType::I64, field.0, Field::StrLength as u16)?
            }
            Measured::Shaped(field, shape) => {
                let mut n = if matches!(shape.kind, Kind::Str) {
                    let field = super::join::contents(rec, field);
                    let n = rec.emit(IrOp::FLOAD, IrType::I64, field.0, Field::StrLength as u16)?;
                    match shape.precision {
                        Some(precision) => {
                            let precision = rec.ki64(precision as i64)?;
                            rec.emit(IrOp::MIN, IrType::I64, n.0, precision.0)?
                        }
                        None => n,
                    }
                } else {
                    int_length(rec, field, shape)?
                };
                if shape.width != 0 {
                    let width = rec.ki64(shape.width as i64)?;
                    n = rec.emit(IrOp::MAX, IrType::I64, n.0, width.0)?;
                }
                n
            }
        };
        length = rec.emit(IrOp::ADD, IrType::I64, length.0, n.0)?;
    }
    Ok(Some(length))
}

/// Both backends can pass the thread, plan, two fields, callee and sink in integer registers.
fn sink_args(ir: &IrBuf, call: IrRef) -> Option<IrRef> {
    let fourth = ir.ins(call).ref1();
    let [_, _, _, p2, p3] = crate::ir::sunk::format_args(ir, fourth)?;
    let none = Some(Value::NONE.to_bits());
    if ir.const_bits(p2) != none || ir.const_bits(p3) != none {
        return None;
    }
    let third = ir.ins(fourth).ref1();
    Some(ir.ins(third).ref1())
}

/// A boxed plan result followed only by its error, refusal and unbox guards.
struct Candidate {
    call: IrRef,
    text: IrRef,
    refused: IrRef,
    lengths: Vec<IrRef>,
}

fn candidate(ir: &IrBuf, text: IrRef, sink_use: Option<IrRef>) -> Option<Candidate> {
    let call = plan_source(ir, text)?;
    let build = ir.ins(call);
    supported(ir, build.ref1())?;
    let js_plan = is_js_plan(ir, text);
    if js_plan && sink_use.is_some() {
        return None;
    }
    let err = IrRef(call.0 + 1);
    if ir.op(err) != IrOp::ERRCHK {
        return None;
    }
    let mut refused = None;
    let mut lengths = Vec::new();
    for r in (call.0 + 1..ir.nins().0).map(IrRef) {
        let ins = ir.ins(r);
        if uses(ins, call) && r != err && r != text {
            let other = if ins.ref1() == call {
                ins.ref2()
            } else {
                ins.ref1()
            };
            if ins.op() != IrOp::NE
                || ir.const_bits(other) != Some(Value::UNBOUND.to_bits())
                || refused.replace(r).is_some()
            {
                return None;
            }
        }
        if uses(ins, text) && Some(r) != sink_use {
            if sink_use.is_some() || !(if js_plan { is_js_length(ins) } else { is_length(ins) }) {
                return None;
            }
            lengths.push(r);
        }
    }
    let snaps = ir.snaps().len() as u32;
    if (0..snaps).any(|n| ir.snap_entries(n).iter().any(|e| e.value() == call)) {
        return None;
    }
    // An input in the next iteration would be a real use not yet visible in this
    // iteration's IR. Do not turn that carried value into a virtual string.
    for e in ir
        .snap_entries(snaps - 1)
        .iter()
        .filter(|e| e.value() == text)
    {
        if ir
            .inst_refs()
            .any(|r| ir.op(r) == IrOp::SLOAD && u32::from(ir.ins(r).op1) == e.slot())
        {
            return None;
        }
    }
    Some(Candidate {
        call,
        text,
        refused: refused?,
        lengths,
    })
}

impl Candidate {
    /// A text read only by exits: the call becomes a load of the heap's allocation-observer
    /// flag, which the refusal guard (its snapshot kept) requires clear; the text a `VSTR`.
    fn lower_unmeasured(self, ir: &mut IrBuf, observed: u64) -> RecResult<()> {
        let Self {
            call,
            text,
            refused,
            ..
        } = self;
        let address = helpers::ir_ok(ir.kptr(observed))?;
        let clear = helpers::ir_ok(ir.k32(IrType::U8, 0))?;
        let args = ir.ins(call).op1;
        let mut put = |r, op, t, a, b| {
            *ir.ins_mut(r).expect("recorded instruction") = IrIns::new(op, t, a, b);
        };
        put(call, IrOp::XLOAD, IrType::U8, address.0, XLOAD_VOLATILE);
        put(IrRef(call.0 + 1), IrOp::NOP, IrType::NIL, 0, 0);
        put(refused, IrOp::EQ, IrType::NIL.guarded(), call.0, clear.0);
        put(text, IrOp::VSTR, IrType::STR, args, 0);
        Ok(())
    }

    fn lower(self, ir: &mut IrBuf) -> RecResult<()> {
        let Self {
            call,
            text,
            refused,
            lengths,
        } = self;
        let zero = helpers::ir_ok(ir.ki64(0))?;
        let length_helper = if lengths.first().is_some_and(|&r| is_js_length(ir.ins(r))) {
            helpers::natives::JS_PLAN_LENGTH
        } else { helpers::STR_PLAN_LEN };
        let args = ir.ins(call).op1;
        let mut put = |r, op, t, a, b| {
            *ir.ins_mut(r).expect("recorded instruction") = IrIns::new(op, t, a, b);
        };
        put(
            call,
            IrOp::CALLL,
            IrType::I64,
            args,
            length_helper.0,
        );
        put(IrRef(call.0 + 1), IrOp::NOP, IrType::NIL, 0, 0);
        // The original refusal's snapshot, not the later len call: an observer or
        // mismatching value replays ordinary formatting and any exception.
        put(refused, IrOp::GE, IrType::NIL.guarded(), call.0, zero.0);
        put(text, IrOp::VSTR, IrType::STR, args, 0);
        for r in ir.inst_refs() {
            let ins = ir.ins_mut(r).expect("recorded instruction");
            let info = ins.op().info();
            if lengths.contains(&r) {
                *ins = IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
                continue;
            }
            if info.op1 == Operand::Ref && lengths.contains(&ins.ref1()) {
                ins.op1 = call.0;
            }
            if info.op2 == Operand::Ref && lengths.contains(&ins.ref2()) {
                ins.op2 = call.0;
            }
        }
        for n in 0..ir.snaps().len() as u32 {
            for e in ir.snap_entries_mut(n) {
                if lengths.contains(&e.value()) {
                    *e = e.with_value(call);
                }
            }
        }
        Ok(())
    }
}

/// The typed text of the `str_plan` call `call`: the `UNBOX` after its error and refusal
/// guards.
fn plan_text(ir: &IrBuf, call: IrRef) -> Option<IrRef> {
    (call.0 + 1..ir.nins().0.min(call.0 + 5))
        .map(IrRef)
        .find(|&r| plan_source(ir, r) == Some(call))
}

/// Fold a sole native use into the plan. Reuse its last two CARG cells to
/// append the guarded callee and the file to the plan's original CARG chain.
fn lower_sink(ir: &mut IrBuf, call: IrRef) -> Option<()> {
    let ins = ir.ins(call);
    if ins.op() != IrOp::CALLS || ins.op2 != helpers::TRACE_NATIVE.0 {
        return None;
    }
    let tail = ins.ref1();
    let tail_cell = ir.get(tail)?;
    let file = tail_cell.ref1();
    let file_cell = ir.get(file)?;
    let text_arg = file_cell.ref1();
    let text_cell = ir.get(text_arg)?;
    let names = ir.get(text_cell.ref1())?;
    if [tail_cell, file_cell, text_cell, names]
        .iter()
        .any(|i| i.op() != IrOp::CARG)
        || ir.const_bits(tail_cell.ref2()) != Some(Value::MISSING.to_bits())
    {
        return None;
    }
    let callee = names.ref1();
    helpers::plan_sink(
        Value::from_bits(ir.const_bits(callee)?),
        Value::from_bits(ir.const_bits(names.ref2())?),
    )?;
    let plan = candidate(ir, text_cell.ref2(), Some(text_arg))?;
    let sink_args = sink_args(ir, plan.call)?;
    // Do not move the allocation past an operation that can observe its absence.
    // Other exits in this range can still materialize it from their stack image.
    if (plan.text.0 + 1..call.0).map(IrRef).any(|r| {
        let op = ir.op(r);
        op.is_call() || op.info().side_effect() || matches!(op, IrOp::CALLG | IrOp::POLL)
    }) {
        return None;
    }
    for (arg, user) in [(text_arg, file), (file, tail), (tail, call)] {
        if ir.inst_refs().any(|r| r != user && uses(ir.ins(r), arg)) {
            return None;
        }
    }

    let args = ir.ins(plan.call).op1;
    let nop = IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
    for r in [plan.call, IrRef(plan.call.0 + 1), plan.refused, text_arg] {
        *ir.ins_mut(r)? = nop;
    }
    *ir.ins_mut(plan.text)? = IrIns::new(IrOp::VSTR, IrType::STR, args, 0);
    *ir.ins_mut(file)? = IrIns::new(IrOp::CARG, IrType::NIL, sink_args.0, callee.0);
    *ir.ins_mut(tail)? = IrIns::new(IrOp::CARG, IrType::NIL, file.0, file_cell.ref2().0);
    ir.ins_mut(call)?.op2 = helpers::STR_PLAN_WRITE.0;
    Some(())
}

/// Every entry in these snapshots is a value (no inlined frames, image slots or delayed
/// stores). The plain trace, saved by `close` before this pass, is never rewritten.
///
/// A text nothing reads but exits (its length computed inline by [`inline_length`]) keeps no
/// call: an exit materialises it from its `VSTR`, and the refusal guard becomes one of no
/// allocation observer at `observed` (the heap's flag, which tracemalloc sets).
pub(super) fn specialize(ir: &mut IrBuf, observed: u64) -> RecResult<bool> {
    if !ir
        .inst_refs()
        .any(|r| ir.op(r) == IrOp::CALLA && ir.ins(r).op2 == helpers::STR_PLAN.0)
    {
        return Ok(false);
    }
    let crosses_python = ir.inst_refs().any(|r| {
        let ins = ir.ins(r);
        ins.op() == IrOp::CALLG
            || (ins.op().is_call()
                && helpers::info(CallId(ins.op2))
                    .effects
                    .contains(Effects::PYTHON))
    });
    if crosses_python
        || (0..ir.snaps().len() as u32).any(|n| {
            ir.snap_entries(n)
                .iter()
                .any(|e| e.is_frame() || e.is_store())
        })
    {
        return Ok(false);
    }
    let mut changed = false;
    for r in ir.inst_refs() {
        let ins = ir.ins(r);
        if (is_length(ins) || is_js_length(ins) && is_js_plan(ir, ins.ref1()))
            && let Some(plan) = candidate(ir, ins.ref1(), None)
        {
            plan.lower(ir)?;
            changed = true;
        } else if lower_sink(ir, r).is_some() {
            changed = true;
        } else if ins.op() == IrOp::CALLA
            && ins.op2 == helpers::STR_PLAN.0
            && let Some(text) = plan_text(ir, r)
            && let Some(plan) = candidate(ir, text, None)
            && plan.lengths.is_empty()
        {
            plan.lower_unmeasured(ir, observed)?;
            changed = true;
        }
    }
    if changed {
        ir.rebuild_chains();
    }
    Ok(changed)
}
