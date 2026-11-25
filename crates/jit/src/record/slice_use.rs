//! A str slice whose only use is an equality, its length or a JS append, without building the slice:
//! `s[a:b] == t` and `len(s[a:b])` in Python, `s.slice(a, b) === t`,
//! `s.substring(a, b) === t` and their `.length` in `JavaScript` (SpiderMonkey's
//! `MCompare::tryFoldStringSubstring`, PyPy's `streq_slice_*` and
//! `VStringSliceInfo.getstrlen`, LuaJIT's `LJFOLD(EQ SNEW KGC)` and `fload_str_len_snew`).
//!
//! As in [`super::split_count`], the slice is recorded as usual; its producer registers a
//! [`Candidate`] only after decoding ahead the exact straight-line shape and proving the
//! registers written on the way dying temporaries. The consumer rolls the group back and
//! records the pure `str_eq_slice` call (and its outcome guard) or the clamped length
//! arithmetic instead; every exit of the replacement resumes at the producer. A trace that
//! stops earlier keeps the real slice.
//!
//! Accepted shapes (`d` the slice, dying at the consumer; `t` a register the group does not
//! write or a str constant):
//!
//! ```text
//! BUILD_SLICE k, p, 2          ; s[a:b] with int or None bounds, no step
//! GET_ITEM d, s, k             ; s an exact str
//! <equality of d and t> | CALL x, d, 1 (builtin len staged at d-2)
//!
//! GET_ITEM_K d, s, K[slice]    ; constant int/None bounds, no step
//! <equality of d and t> | CALL x, d, 1
//!
//! CALL_METHOD d, s, n          ; s.slice(a, b) / s.substring(a, b), n <= 2 int or absent
//!                              ; arguments, s a string of at most two-byte units
//! <JS equality of d and t> | JS_GET_PROP x, d, "length"
//! JS_BINOP x, t, d, ADD       ; `slice` only; t and s exact strings of any width
//! ```

use abi::{Op, Value};
use compiler::CodeFlags;
use compiler::opflags::{JS_BINOP_K_LEFT, JS_OP_ADD};
use objects::descr::{self, NativeEntry};
use objects::list;
use objects::string::{self, Str};
use objects::{Gc, Intrinsic};
use vm::js_runtime::JsLeaf;

use super::access::{self, runtime, slice_typed, value_ref, widen};
use super::case_eq::{Operand, equality, known, restart, writes_die};
use super::{Group, Insn, RecResult, Recorder, Scratch, calls, decode, join};
use crate::helpers;
use crate::ir::ops::conv_mode;
use crate::ir::{Field, IrOp, IrRef, IrType};

/// The only use of the slice.
#[derive(Clone, Copy)]
enum Use {
    /// An equality with the operand.
    Equality { negated: bool, other: Operand },
    /// Builtin `len`, staged in this register.
    Len { callee: usize },
    /// `JavaScript` `.length`.
    Length,
    /// `prefix + s.slice(start, end)`, with no other use of the slice.
    Append { prefix: Operand },
}

/// A possible fused slice use. An append can also start inside a plain inlined frame.
pub(super) struct Candidate {
    /// The producer, after the reads of its operands.
    group: Group,
    code: Gc<vm::code::Code>,
    base: usize,
    /// [`helpers::STR_SLICE_PY`], [`helpers::STR_SLICE_JS`] or [`helpers::STR_SUBSTRING_JS`].
    kind: i64,
    /// The sliced str.
    text: IrRef,
    /// The start and stop operands with their values at recording.
    bounds: [(IrRef, Value); 2],
    /// The text's length at recording.
    len_now: usize,
    /// The register the slice lands in.
    result: usize,
    consumer: Use,
    /// `substring`'s callee and its value: recorded as `CALLG`, its pin goes with the group.
    callee: Option<(IrRef, Value)>,
    /// The consumer's pc, the recorder's instruction count there and the `CALLG` count.
    at: u32,
    count: u32,
    callgs: u32,
}

/// Whether `callee` is the builtin `len`.
fn builtin_len(callee: Value) -> bool {
    matches!(descr::native_entry(callee), Some(NativeEntry::Bound { def, .. })
        if def.intrinsic == Some(Intrinsic::Len))
}

/// The use of the slice in `result` by `consumer`, with the register `consumer` writes and
/// its branch target. `writes` are the registers the group writes before it.
fn use_of(
    rec: &Recorder,
    consumer: &Insn,
    result: usize,
    writes: &[usize],
    producer_pc: u32,
) -> Option<Use> {
    let js = rec.code().has_flags(CodeFlags::JS);
    let (found, written, target) = if let Some(eq) = equality(rec, consumer) {
        let other = eq.other(result)?;
        if matches!(other, Operand::Reg(slot) if writes.contains(&slot)) {
            return None;
        }
        (Use::Equality { negated: eq.negated, other }, eq.result, eq.target)
    } else if !js && consumer.op == Op::CALL && consumer.c == 1 && consumer.b == result {
        // Consult only a callee staged (and so rooted) before the producer.
        let callee = consumer.b.checked_sub(2)?;
        let before = rec.live.index_of(producer_pc)?;
        if writes.contains(&callee)
            || !rec.live.contains(before, callee as u32)
            || !builtin_len(rec.value(callee))
        {
            return None;
        }
        (Use::Len { callee }, Some(consumer.a), None)
    } else if js && consumer.op == Op::JS_GET_PROP && consumer.b == result {
        let name = Gc::<Str>::exact(rec.code().attr_sites().get(consumer.c)?.name)?;
        if string::narrow_units(&name) != Some(b"length".as_slice()) {
            return None;
        }
        (Use::Length, Some(consumer.a), None)
    } else {
        return None;
    };
    writes_die(rec, consumer, written, target, writes).then_some(found)
}

/// Registers a candidate for the producer `insn`, the consumer `distance` instructions on.
#[expect(clippy::too_many_arguments, reason = "one candidate's parts")]
fn register(
    rec: &mut Recorder,
    insn: &Insn,
    kind: i64,
    text: (IrRef, Gc<Str>),
    bounds: [(IrRef, Value); 2],
    result: usize,
    (consumer, at, distance): (Use, u32, u32),
    callee: Option<(IrRef, Value)>,
) {
    rec.slice_use = Some(Candidate {
        group: Group {
            start: rec.ir.nins(),
            slots: rec.slots.clone(),
            pc: insn.pc,
        },
        code: rec.code(),
        base: rec.baseslot,
        kind,
        text: text.0,
        bounds,
        len_now: string::len(text.1),
        result,
        consumer,
        callee,
        at,
        count: rec.count + distance,
        // `substring` itself runs as a `CALLG` step.
        callgs: rec.callgs + u32::from(callee.is_some()),
    });
}

/// Whether the recording may register a group now.
fn eligible(rec: &Recorder) -> bool {
    rec.frames.is_empty() && unobserved(rec)
}

fn unobserved(rec: &Recorder) -> bool {
    rec.elided.is_none()
        && rec.snap_override.is_none()
        && !runtime(rec).heap().alloc_observed()
}

/// `BUILD_SLICE A, B, 2` of int or `None` parts keying the exact-str subscript right after
/// it (the subscript recorded as usual inside the group).
pub(super) fn python_slice(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if insn.c != 2 || !eligible(rec) || rec.code().has_flags(CodeFlags::JS) {
        return Ok(());
    }
    let Some(item) = decode(rec.code(), insn.next) else {
        return Ok(());
    };
    if item.op != Op::GET_ITEM || item.c != insn.a || item.b == insn.a {
        return Ok(());
    }
    let parts = [rec.value(insn.b), rec.value(insn.b + 1)];
    let Some(text) = Gc::<Str>::exact(rec.value(item.b)) else {
        return Ok(());
    };
    if !parts.into_iter().all(list::unit_part) {
        return Ok(());
    }
    let Some(consumer) = decode(rec.code(), item.next) else {
        return Ok(());
    };
    let Some(found) = use_of(rec, &consumer, item.a, &[insn.a, item.a], insn.pc) else {
        return Ok(());
    };
    let source = rec.get(item.b)?;
    let start = value_ref(rec, insn.b)?;
    let stop = value_ref(rec, insn.b + 1)?;
    let bounds = [(start, parts[0]), (stop, parts[1])];
    register(rec, insn, helpers::STR_SLICE_PY, (source, text), bounds, item.a, (found, consumer.pc, 2), None);
    Ok(())
}

/// `GET_ITEM_K A, B, K` of an exact str and a constant slice of int or `None` bounds without
/// a step.
pub(super) fn python_constant_slice(
    rec: &mut Recorder,
    insn: &Insn,
    slice: Gc<objects::slice::Slice>,
) -> RecResult<()> {
    let (start, stop, step) = objects::slice::parts(slice);
    let Some(text) = Gc::<Str>::exact(rec.value(insn.b)) else {
        return Ok(());
    };
    if insn.op != Op::GET_ITEM_K
        || !eligible(rec)
        || !step.is_none()
        || !list::unit_part(start)
        || !list::unit_part(stop)
    {
        return Ok(());
    }
    let Some(consumer) = decode(rec.code(), insn.next) else {
        return Ok(());
    };
    let Some(found) = use_of(rec, &consumer, insn.a, &[insn.a], insn.pc) else {
        return Ok(());
    };
    let source = rec.get(insn.b)?;
    let bounds = [(rec.constant(start)?, start), (rec.constant(stop)?, stop)];
    register(rec, insn, helpers::STR_SLICE_PY, (source, text), bounds, insn.a, (found, consumer.pc, 1), None);
    Ok(())
}

/// The observed `JavaScript` index arguments of the method call `insn` (receiver in B),
/// `undefined` when absent; `None` unless each is an int or `undefined`.
fn js_arguments(rec: &Recorder, insn: &Insn) -> Option<[Value; 2]> {
    if insn.op != Op::CALL_METHOD || insn.c > 2 {
        return None;
    }
    let argument = |index: usize| {
        if index < insn.c { rec.value(insn.b + 1 + index) } else { Value::UNDEFINED }
    };
    let values = [argument(0), argument(1)];
    values
        .iter()
        .all(|value| value.is_int() || value.is_undefined())
        .then_some(values)
}

/// A string whose UTF-16 length is its unit count.
fn js_text(value: Value) -> Option<Gc<Str>> {
    Gc::<Str>::exact(value).filter(|&text| string::unit_width(text) <= 2)
}

/// A `slice` leaf call on a string (`this`, arguments `args`), its callee guarded.
pub(super) fn js_producer(rec: &mut Recorder, insn: &Insn, leaf: JsLeaf, this: IrRef, args: [IrRef; 2]) {
    if leaf != JsLeaf::StringSlice || !unobserved(rec)
        || (!rec.frames.is_empty() && (rec.run.is_some()
            || rec.frames.iter().any(|frame| !frame.plain_return() || frame.generator.is_some())))
    {
        return;
    }
    let Some(values) = js_arguments(rec, insn) else { return };
    let Some(text) = Gc::<Str>::exact(rec.value(insn.b)) else { return };
    let Some(consumer) = decode(rec.code(), insn.next) else { return };
    let found = append_use(rec, &consumer, insn.a).or_else(|| {
        if !rec.frames.is_empty() || string::unit_width(text) > 2 { return None; }
        use_of(rec, &consumer, insn.a, &[insn.a], insn.pc)
    });
    let Some(found) = found else { return };
    let bounds = [(args[0], values[0]), (args[1], values[1])];
    register(rec, insn, helpers::STR_SLICE_JS, (this, text), bounds, insn.a, (found, consumer.pc, 1), None);
}

/// Only an immediate `prefix + slice` of a dying temporary: no intervening operation,
/// operand evaluation, or alias read. A constant on the right is *not* this shape.
fn append_use(rec: &Recorder, add: &Insn, result: usize) -> Option<Use> {
    let prefix = match add.op {
        Op::JS_BINOP if add.x == JS_OP_ADD && add.c == result && add.b != result => Operand::Reg(add.b),
        Op::JS_BINOP_K if add.x == (JS_OP_ADD | JS_BINOP_K_LEFT) && add.b == result => {
            Operand::Const(*rec.code().consts().get(add.c)?)
        }
        _ => return None,
    };
    writes_die(rec, add, Some(add.a), None, &[result]).then_some(Use::Append { prefix })
}

/// `String.prototype.substring` called as a method on a string: no lowering of its own (a
/// `CALLG` step), so the group starts before the call's guards and its consumer guards the
/// callee again.
pub(super) fn js_substring(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
) -> RecResult<()> {
    let substring = descr::native_def(callee).is_some_and(|def| def.js_receiver && def.name == "substring");
    if !substring || !rec.code().has_flags(CodeFlags::JS) || !eligible(rec) {
        return Ok(());
    }
    let (Some(text), Some(values)) = (js_text(rec.value(insn.b)), js_arguments(rec, insn)) else {
        return Ok(());
    };
    let Some(consumer) = decode(rec.code(), insn.next) else {
        return Ok(());
    };
    let Some(found) = use_of(rec, &consumer, insn.a, &[insn.a], insn.pc) else {
        return Ok(());
    };
    let target = value_ref(rec, callee_slot)?;
    let source = rec.get(insn.b)?;
    let mut bounds = [(IrRef::NONE, Value::UNDEFINED); 2];
    for (index, bound) in bounds.iter_mut().enumerate() {
        *bound = if index < insn.c {
            (value_ref(rec, insn.b + 1 + index)?, values[index])
        } else {
            (rec.kval(Value::UNDEFINED)?, Value::UNDEFINED)
        };
    }
    let kind = helpers::STR_SUBSTRING_JS;
    register(rec, insn, kind, (source, text), bounds, insn.a, (found, consumer.pc, 1), Some((target, callee)));
    Ok(())
}

/// Takes the candidate waiting for `insn` when it is still valid there.
fn take(rec: &mut Recorder, insn: &Insn) -> Option<Candidate> {
    if rec.slice_use.as_ref().is_none_or(|plan| plan.at != insn.pc) {
        return None;
    }
    let plan = rec.slice_use.take()?;
    (rec.code() == plan.code && rec.baseslot == plan.base
        && rec.count == plan.count && rec.callgs == plan.callgs).then_some(plan)
}

/// Rolls the group back and records what every fused use needs first: the allocation
/// observer guard, `substring`'s callee and the typed text.
fn begin(rec: &mut Recorder, plan: &Candidate) -> RecResult<IrRef> {
    restart(rec, plan.group.clone());
    helpers::guard_unobserved_allocs(rec)?;
    if let Some((target, callee)) = plan.callee {
        let function = calls::guard_identity(rec, target, callee)?;
        let def = descr::native_def(callee).expect("substring is native");
        let current = rec.emit(IrOp::FLOAD, IrType::PTR, function.0, Field::NativeDef as u16)?;
        let expected = access::kptr(rec, core::ptr::from_ref(def).addr())?;
        rec.guard(IrOp::EQ, current, expected)?;
    }
    slice_typed(rec, plan.text, IrType::STR)
}

/// The equality `insn` with a registered slice: the `str_eq_slice` call and its outcome
/// guard, and the outcome for `after`.
pub(super) fn consume_equality(rec: &mut Recorder, insn: &Insn) -> RecResult<Option<Scratch>> {
    let Some(plan) = take(rec, insn) else {
        return Ok(None);
    };
    let Use::Equality { negated, other } = plan.consumer else {
        return Ok(None);
    };
    let other_value = match other {
        Operand::Reg(slot) => rec.value(slot),
        Operand::Const(value) => value,
    };
    let (Some(slice), Some(other_text)) =
        (Gc::<Str>::exact(rec.value(plan.result)), Gc::<Str>::exact(other_value))
    else {
        return Ok(None);
    };
    let equal = string::eq(slice, other_text);
    let text = begin(rec, &plan)?;
    let other = match other {
        Operand::Reg(slot) => rec.get(slot)?,
        Operand::Const(value) => rec.constant(value)?,
    };
    let [(start, _), (stop, _)] = plan.bounds;
    let mode = rec.ki64(plan.kind)?;
    let outcome = helpers::call(rec, helpers::STR_EQ_SLICE, &[text, start, stop, other, mode])?;
    let expected = rec.kval(Value::from_bool(equal))?;
    rec.guard(IrOp::EQ, outcome, expected)?;
    rec.pc = insn.pc;
    rec.needsnap = true;
    Ok(Some(known(equal != negated)))
}

/// Replace the already guarded `String.prototype.slice` call and its consuming `+`.
/// On a refusal the snapshot contains the original method and arguments, not the
/// speculative string. No replay of evaluation of the operands or property lookup.
pub(super) fn consume_append(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let Some(plan) = take(rec, insn) else { return Ok(false) };
    let Use::Append { prefix } = plan.consumer else { return Ok(false) };
    let value = match prefix {
        Operand::Reg(slot) => rec.value(slot),
        Operand::Const(value) => value,
    };
    if Gc::<Str>::exact(value).is_none() { return Ok(false); }
    restart(rec, plan.group);
    helpers::guard_unobserved_allocs(rec)?;
    let source = slice_typed(rec, plan.text, IrType::STR)?;
    let left = match prefix {
        Operand::Reg(slot) => rec.get(slot)?,
        Operand::Const(value) => rec.constant(value)?,
    };
    let left = slice_typed(rec, left, IrType::STR)?;
    let start = js_bound(rec, plan.bounds[0], 0)?;
    let end = js_bound(rec, plan.bounds[1], i64::MAX)?;
    let joined = helpers::call(rec, helpers::natives::JS_APPEND_SLICE, &[left, source, start, end])?;
    // A tool becoming active or an allocation failure returns MISSING. Retry the two
    // original instructions so events/errors have their original bytecode location.
    let result = rec.emit(IrOp::UNBOX, IrType::STR.guarded(), joined.0, 0)?;
    rec.pc = insn.pc;
    rec.needsnap = true;
    rec.set(insn.a, result);
    Ok(true)
}

/// Integer/default operand of a primitive JS string range call. Guard the live
/// value first: `undefined` means the default, not a conversion to Number.
pub(super) fn js_bound(rec: &mut Recorder, (part, observed): (IrRef, Value), default: i64) -> RecResult<IrRef> {
    if observed.is_int() {
        let int = slice_typed(rec, part, IrType::INT)?;
        widen(rec, int)
    } else {
        debug_assert!(observed.is_undefined());
        if rec.ir().const_bits(part) != Some(Value::UNDEFINED.to_bits()) {
            let value = rec.boxed(part)?;
            let undefined = rec.kval(Value::UNDEFINED)?;
            rec.guard(IrOp::EQ, value, undefined)?;
        }
        rec.ki64(default)
    }
}

/// `CALL A, B, 1` of builtin `len` (in `callee_slot`) on a registered Python slice: the
/// clamped length to A.
pub(super) fn consume_len(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
) -> RecResult<bool> {
    let Some(plan) = take(rec, insn) else {
        return Ok(false);
    };
    if !matches!(plan.consumer, Use::Len { callee: slot } if slot == callee_slot)
        || !builtin_len(callee)
        || !rec.value(insn.b).is_str()
    {
        return Ok(false);
    }
    let text = begin(rec, &plan)?;
    let target = value_ref(rec, callee_slot)?;
    calls::guard_identity(rec, target, callee)?;
    let count = length(rec, &plan, text)?;
    rec.pc = insn.pc;
    rec.needsnap = true;
    rec.set(insn.a, count);
    Ok(true)
}

/// `JS_GET_PROP A, B, "length"` of a registered `JavaScript` slice: the clamped length to A.
pub(super) fn consume_length(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let Some(plan) = take(rec, insn) else {
        return Ok(false);
    };
    if !matches!(plan.consumer, Use::Length) || !rec.value(insn.b).is_str() {
        return Ok(false);
    }
    let text = begin(rec, &plan)?;
    let count = length(rec, &plan, text)?;
    rec.pc = insn.pc;
    rec.needsnap = true;
    rec.set(insn.a, count);
    Ok(true)
}

/// The length of the slice as an `int`: the stored length (guarded free of astral code
/// points for `JavaScript`, as `.length` counts UTF-16 units), the clamped bounds, their
/// difference. Python's bounds and `slice`'s count from the end when negative; `substring`'s
/// clamp at 0 and swap.
fn length(rec: &mut Recorder, plan: &Candidate, text: IrRef) -> RecResult<IrRef> {
    let source = join::contents(rec, text);
    let js = plan.kind != helpers::STR_SLICE_PY;
    let zero = rec.ki64(0)?;
    if js {
        let state = rec.emit(IrOp::FLOAD, IrType::U32, source.0, Field::StrState as u16)?;
        let state = rec.emit(IrOp::CONV, IrType::I64, state.0, conv_mode(IrType::U32, IrType::I64))?;
        let mask = rec.ki64(7)?;
        let width = rec.emit(IrOp::BAND, IrType::I64, state.0, mask.0)?;
        let two = rec.ki64(2)?;
        rec.guard(IrOp::LE, width, two)?;
    }
    let len = rec.emit(IrOp::FLOAD, IrType::I64, source.0, Field::StrLength as u16)?;
    let mut ends = [zero, len];
    for (end, (part, observed)) in ends.iter_mut().zip(plan.bounds) {
        if js && observed.is_undefined() {
            if rec.ir().const_bits(part) != Some(Value::UNDEFINED.to_bits()) {
                let boxed = rec.boxed(part)?;
                let undefined = rec.kval(Value::UNDEFINED)?;
                rec.guard(IrOp::EQ, boxed, undefined)?;
            }
        } else if plan.kind == helpers::STR_SUBSTRING_JS {
            let int = slice_typed(rec, part, IrType::INT)?;
            let index = widen(rec, int)?;
            let below = rec.emit(IrOp::MIN, IrType::I64, index.0, len.0)?;
            *end = rec.emit(IrOp::MAX, IrType::I64, below.0, zero.0)?;
        } else {
            // Python's `None` and int bounds; `slice`'s int bounds clamp the same way.
            *end = access::unit_bound(rec, (part, observed), len, plan.len_now, *end)?;
        }
    }
    let [lo, hi] = ends;
    let count = if plan.kind == helpers::STR_SUBSTRING_JS {
        let high = rec.emit(IrOp::MAX, IrType::I64, lo.0, hi.0)?;
        let low = rec.emit(IrOp::MIN, IrType::I64, lo.0, hi.0)?;
        rec.emit(IrOp::SUB, IrType::I64, high.0, low.0)?
    } else {
        let difference = rec.emit(IrOp::SUB, IrType::I64, hi.0, lo.0)?;
        rec.emit(IrOp::MAX, IrType::I64, difference.0, zero.0)?
    };
    rec.emit(
        IrOp::CONV,
        IrType::INT.guarded(),
        count.0,
        conv_mode(IrType::I64, IrType::INT),
    )
}
