//! A large exact-string join often reads the same immutable items on each loop iteration.
//! Keep a bounded, trace-rooted content witness, never the observable result object:
//! `NEWSTR` makes a distinct result when it escapes, or rematerialises it on exit.

use abi::Value;
use objects::descr::{self, NativeEntry};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Gc};

use super::access::{runtime, runtime_mut, value_ref};
use super::{Abort, Insn, RecResult, Recorder, calls};
use crate::helpers;
use crate::ir::{IrOp, IrRef, IrType};

// Bound both the number of retained references and the template (at most 4 bytes per
// code point). Smaller joins already have direct low-overhead lowerings.
const MAX_PARTS: usize = 1024;
const MAX_POINTS: usize = 16 * 1024;

/// The source whose *contents and exact type*, but not identity, are interchangeable with
/// `text`. Only use for operations insensitive to identity.
pub(super) fn contents(rec: &mut Recorder, text: IrRef) -> IrRef {
    if !text.is_const() && rec.ir().op(text) == IrOp::NEWSTR {
        rec.ir().ins(text).ref1()
    } else {
        text
    }
}

pub(super) fn known_text(rec: &mut Recorder, text: IrRef) -> Option<Gc<Str>> {
    let source = contents(rec, text);
    let value = Value::from_bits(rec.ir().const_bits(source)?);
    Gc::<Str>::exact(value)
}

/// Record a join if capturing its exact inputs buys a bounded plan. Only two-or-more-item
/// joins with a nonempty result produce fresh identities (empty results are canonical).
pub(super) fn record(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    separator: Value,
) -> RecResult<bool> {
    let Some(separator_str) = Gc::<Str>::exact(separator) else {
        return Ok(false);
    };
    if !matches!(descr::native_entry(callee), Some(NativeEntry::Unbound { def, owner })
        if def.name == "join" && owner == runtime(rec).ty(BuiltinType::Str))
    {
        return Ok(false);
    }
    let items = rec.value(insn.b + 1);
    let list = Gc::<List>::exact(items);
    let tuple = Gc::<Tuple>::exact(items);
    let parts = match (&list, &tuple) {
        // SAFETY: recording is synchronous with the interpreter stopped. None of the
        // following operations runs Python or changes the list. Its slot roots its items.
        (Some(list), _) => unsafe { list::items_slice(list) },
        (_, Some(tuple)) => tuple::as_slice(tuple),
        _ => return Ok(false),
    };
    if !(helpers::JOIN_MAX + 1..=MAX_PARTS).contains(&parts.len())
        || runtime(rec).heap().alloc_observed()
    {
        return Ok(false);
    }
    let mut length = string::len(separator_str).saturating_mul(parts.len() - 1);
    for &part in parts {
        let Some(text) = Gc::<Str>::exact(part) else {
            return Ok(false);
        };
        length = length.saturating_add(string::len(text));
        if length > MAX_POINTS {
            return Ok(false);
        }
    }
    // The plan pays only when the same contents come round each iteration: a list the loop
    // frame holds across iterations, in a root loop. A side, entry or continuation trace (or a
    // list made in the trace) would grow one side trace per distinct contents, each a full
    // compare that fails for every other.
    let seq_slot = rec.get_val(insn.b + 1)?;
    let invariant = !seq_slot.is_const()
        && rec.ir().op(seq_slot) == IrOp::SLOAD
        && rec.frames.is_empty()
        && !(rec.side || rec.entry || rec.stitch);
    if list.is_some() && !invariant {
        return Ok(false);
    }
    let target = value_ref(rec, callee_slot)?;
    calls::guard_identity(rec, target, callee)?;
    let sep = rec.get(insn.b)?;
    calls::guard_identity(rec, sep, separator)?;
    let seq = rec.get(insn.b + 1)?;
    if list.is_some() {
        let rt = runtime_mut(rec);
        let witness = tuple::from_slice(rt, parts).map_err(|_| {
            rt.clear_exception();
            Abort("join witness allocation")
        })?;
        let witness = rec.kobj(witness)?;
        let matches = helpers::call(rec, helpers::LIST_ITEMS_MATCH, &[seq, witness])?;
        let one = rec.ki64(1)?;
        rec.guard(IrOp::EQ, matches, one)?;
    } else {
        // A tuple is immutable; its identity proves both shape and all element identities.
        calls::guard_identity(rec, seq, items)?;
    }
    if length == 0 {
        let empty = rec.kobj(runtime(rec).shared().consts.empty_str)?;
        rec.set(insn.a, empty);
        return Ok(true);
    }
    helpers::guard_unobserved_allocs(rec)?;
    let rt = runtime_mut(rec);
    let template = string::join_parts(rt, separator_str, parts).map_err(|_| {
        rt.clear_exception();
        Abort("join template allocation")
    })?;
    let template = rec.kobj(template)?;
    let result = rec.emit(IrOp::NEWSTR, IrType::STR.guarded(), template.0, 0)?;
    rec.set(insn.a, result);
    Ok(true)
}

/// `s.count(needle)` when both contents are fixed by the trace. No argument coercion,
/// method dispatch, allocation or Python comparison is elided for a non-exact operand.
pub(super) fn count(
    rec: &mut Recorder,
    insn: &Insn,
    callee: Value,
    receiver: IrRef,
) -> RecResult<bool> {
    if insn.c != 1
        || !matches!(descr::native_entry(callee), Some(NativeEntry::Unbound { def, owner })
            if def.name == "count" && owner == runtime(rec).ty(BuiltinType::Str))
    {
        return Ok(false);
    }
    let Some(text) = known_text(rec, receiver) else {
        return Ok(false);
    };
    let arg = rec.get(insn.b + 1)?;
    let Some(needle) = known_text(rec, arg) else {
        return Ok(false);
    };
    let count = string::count_range(text, needle, 0, string::len(text));
    let Some(value) = i64::try_from(count).ok().and_then(Value::int) else {
        return Ok(false);
    };
    let result = rec.constant(value)?;
    rec.set(insn.a, result);
    Ok(true)
}
