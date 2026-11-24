//! `len(s.split())`, optionally after ASCII `s.upper()`. Record the ordinary calls first:
//! a trace that stops before `len` must still leave a real string/list in the frame.
//! Only at the consuming call do we replace their IR, after proving that all intervening
//! writes die there. Guards of the replacement resume at the original method call.

use abi::{Kind, Op, Value};
use objects::descr::{self, NativeEntry};
use objects::string::{self, Str};
use objects::{BuiltinType, Gc, Intrinsic, mro};

use super::access::{guard_type_version, runtime, value_ref};
use super::{Group, Insn, RecResult, Recorder, calls, decode};
use crate::helpers;
use crate::ir::ops::conv_mode;
use crate::ir::{IrOp, IrRef, IrType};

/// A possible split/length fusion in the loop frame.
pub(super) struct Candidate {
    /// The producer, after its callee identity and exact receiver guards.
    group: Group,
    text: IrRef,
    upper: bool,
    /// The literal-separator operand for JavaScript; Python splits on whitespace.
    js_separator: Option<IrRef>,
    /// The exact straight-line consumer in the same recording, with no interpreter steps.
    at: u32,
    /// The recorder's instruction count at the consumer.
    count: u32,
    callgs: u32,
}

/// Whether `callee` is the builtin `len` (also the consumer of [`super::encode_len`]).
pub(super) fn builtin_len(callee: Value) -> bool {
    matches!(descr::native_entry(callee), Some(NativeEntry::Bound { def, .. })
        if def.intrinsic == Some(Intrinsic::Len))
}

/// The next `CALL len` and its distance in instructions, if the intervening instructions
/// do nothing except look up and call exact `str.split` (in the `upper` case). Every
/// intermediate destination must be a dying temporary, not a local or the staged callee.
pub(super) fn consumer(rec: &Recorder, insn: &Insn, upper: bool) -> Option<(Insn, u32)> {
    let code = rec.code();
    let mut writes = [insn.a; 4];
    let (split, distance) = if upper {
        let load = decode(code, insn.next)?;
        let split = decode(code, load.next)?;
        if load.op != Op::LOAD_METHOD
            || load.b != insn.a
            || split.op != Op::CALL_METHOD
            || split.b != load.a + 2
            || split.c != 0
        {
            return None;
        }
        let rt = runtime(rec);
        let ty = rt.ty(BuiltinType::Str);
        let name = Gc::<Str>::exact(code.attr_sites().get(load.c)?.name)?;
        let attr = mro::lookup_cached(rt, ty, name)?;
        if !matches!(descr::native_entry(attr), Some(NativeEntry::Unbound { def, owner })
            if def.name == "split" && owner == ty)
        {
            return None;
        }
        writes[1..].copy_from_slice(&[load.a, split.b, split.a]);
        (split, 3)
    } else {
        (*insn, 1)
    };
    let len = decode(code, split.next)?;
    let callee = len.b.checked_sub(2)?;
    if len.op != Op::CALL || len.c != 1 || len.b != split.a {
        return None;
    }
    let after = rec.live.index_of(len.next)?;
    let dead = writes.iter().all(|&slot| {
        slot >= code.nlocals()
            && slot != callee
            && (slot == len.a || !rec.live.contains(after, slot as u32))
    });
    // Consult only an already staged (and therefore rooted) callee.
    let before = rec.live.index_of(insn.pc)?;
    (dead && rec.live.contains(before, callee as u32) && builtin_len(rec.value(callee)))
        .then_some((len, distance))
}

/// A no-argument native call, its descriptor identity and exact-str receiver already guarded.
pub(super) fn producer(
    rec: &mut Recorder,
    insn: &Insn,
    callee: Value,
    text: IrRef,
) -> RecResult<()> {
    if !rec.frames.is_empty() || rec.elided.is_some() || rec.snap_override.is_some() {
        return Ok(());
    }
    let Some(NativeEntry::Unbound { def, owner }) = descr::native_entry(callee) else {
        return Ok(());
    };
    let upper = def.name == "upper";
    if (!upper && def.name != "split")
        || owner != runtime(rec).ty(BuiltinType::Str)
        || (upper && !Gc::<Str>::exact(rec.value(insn.b)).is_some_and(string::is_ascii))
    {
        return Ok(());
    }
    let Some((len, distance)) = consumer(rec, insn, upper) else {
        return Ok(());
    };
    let step = rec.count + distance;
    if rec
        .split_count
        .as_ref()
        .is_some_and(|p| p.at == len.pc && p.count == step && p.callgs == rec.callgs)
    {
        // The `split` inside the already eligible `upper().split()` group.
        return Ok(());
    }
    if runtime(rec).heap().alloc_observed() {
        return Ok(());
    }
    if upper {
        // The uppercase result has the same exact type. Protect the split descriptor we
        // looked up on it before dropping its LOAD_METHOD and that instruction's guards.
        let version = owner.version.get();
        if version == 0 {
            return Ok(());
        }
        guard_type_version(rec, text, version)?;
    }
    rec.split_count = Some(Candidate {
        group: Group {
            start: rec.ir.nins(),
            slots: rec.slots.clone(),
            pc: insn.pc,
        },
        text,
        upper,
        js_separator: None,
        at: len.pc,
        count: step,
        callgs: rec.callgs,
    });
    Ok(())
}

/// Commit a complete group; partial traces retain the ordinary producers and snapshots.
pub(super) fn consume(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
) -> RecResult<bool> {
    let Some(plan) = rec.split_count.take() else {
        return Ok(false);
    };
    if !rec.frames.is_empty()
        || insn.pc != plan.at
        || rec.count != plan.count
        || rec.callgs != plan.callgs
        || !builtin_len(callee)
        || !rec.value(insn.b).is_kind(Kind::List)
    {
        return Ok(false);
    }
    // Nothing live was written by the dropped region. As in `fuse_previous`, failures
    // and stitches roll the whole group back, not just its consumer.
    rec.ir.rollback(plan.group.start);
    rec.slots.clone_from(&plan.group.slots);
    rec.insn_slots.clone_from(&plan.group.slots);
    rec.insn_start = plan.group.start;
    rec.pc = plan.group.pc;
    rec.fused = Some(plan.group);
    rec.fresh = None;
    rec.needsnap = true;
    let target = value_ref(rec, callee_slot)?;
    calls::guard_identity(rec, target, callee)?;
    let fixed = super::join::known_text(rec, plan.text)
        .filter(|&text| !plan.upper || string::is_ascii(text))
        .and_then(|text| i64::try_from(string::split_word_count(text)).ok())
        .and_then(Value::int);
    // Both paths drop allocations. Guard at the producer even when an earlier join
    // already checked: Python may have installed an observer in between.
    helpers::guard_unobserved_allocs(rec)?;
    let count = if let Some(fixed) = fixed {
        rec.constant(fixed)?
    } else {
        let upper = rec.ki64(i64::from(plan.upper))?;
        let count = helpers::call(rec, helpers::STR_SPLIT_COUNT, &[plan.text, upper])?;
        let zero = rec.ki64(0)?;
        rec.guard(IrOp::GE, count, zero)?;
        rec.emit(
            IrOp::CONV,
            IrType::INT.guarded(),
            count.0,
            conv_mode(IrType::I64, IrType::INT),
        )?
    };
    rec.pc = insn.pc;
    rec.needsnap = true;
    rec.set(insn.a, count);
    Ok(true)
}

/// Retain the ordinary split until the following bytecode actually reads its length.
/// The caller already guarded the immutable native definition and materialized operands.
pub(super) fn js_producer(rec: &mut Recorder, insn: &Insn, text: IrRef, separator: IrRef) {
    if !rec.frames.is_empty() || rec.elided.is_some() || rec.snap_override.is_some()
        || runtime(rec).heap().alloc_observed() { return; }
    let code = rec.code();
    let Some(len) = decode(code, insn.next) else { return };
    if len.op != Op::JS_GET_PROP || len.b != insn.a || insn.a < code.nlocals() { return; }
    let Some(name) = code.attr_sites().get(len.c).and_then(|site| Gc::<Str>::exact(site.name)) else { return };
    if string::narrow_units(&name) != Some(b"length".as_slice()) { return; }
    let Some(after) = rec.live.index_of(len.next) else { return };
    if insn.a != len.a && rec.live.contains(after, insn.a as u32) { return; }
    rec.split_count = Some(Candidate {
        group: Group { start: rec.ir.nins(), slots: rec.slots.clone(), pc: insn.pc },
        text, upper: false, js_separator: Some(separator), at: len.pc,
        count: rec.count + 1, callgs: rec.callgs,
    });
}

/// Replace an adjacent literal split and its sole observable use with a count.
pub(super) fn js_consume(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let Some(plan) = rec.split_count.as_ref() else { return Ok(false) };
    let Some(separator) = plan.js_separator else { return Ok(false) };
    if plan.at != insn.pc || plan.count != rec.count || plan.callgs != rec.callgs
        || !rec.frames.is_empty() || !rec.value(insn.b).is_kind(Kind::List) { return Ok(false); }
    let plan = rec.split_count.take().expect("checked split");
    rec.ir.rollback(plan.group.start);
    rec.slots.clone_from(&plan.group.slots);
    rec.insn_slots.clone_from(&plan.group.slots);
    rec.insn_start = plan.group.start;
    rec.pc = plan.group.pc;
    rec.fused = Some(plan.group);
    rec.fresh = None;
    rec.needsnap = true;
    // Both operands' contents fixed by the trace: the count is a constant.
    let text = super::join::known_text(rec, plan.text);
    let pattern = super::join::known_text(rec, separator);
    let fixed = text.zip(pattern)
        .and_then(|(text, pattern)| helpers::natives::split_count(text, pattern.value(runtime(rec))))
        .and_then(|count| i64::try_from(count).ok())
        .and_then(Value::int);
    helpers::guard_unobserved_allocs(rec)?;
    let count = if let Some(fixed) = fixed {
        rec.constant(fixed)?
    } else {
        let count = helpers::call(rec, helpers::natives::JS_SPLIT_LENGTH, &[plan.text, separator])?;
        let zero = rec.ki64(0)?;
        rec.guard(IrOp::GE, count, zero)?;
        rec.emit(IrOp::CONV, IrType::INT.guarded(), count.0, conv_mode(IrType::I64, IrType::INT))?
    };
    rec.pc = insn.pc;
    rec.needsnap = true;
    rec.set(insn.a, count);
    Ok(true)
}
