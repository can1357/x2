//! A large exact-string join often reads the same immutable items on each loop iteration.
//! Keep a bounded, trace-rooted content witness, never the observable result object:
//! `NEWSTR` makes a distinct result when it escapes, or rematerialises it on exit.
//!
//! Python `sep.join(items)` and JavaScript `items.join(sep)` share the plan. A string whose
//! content the plan (or a constant) fixes then folds its content-only uses: `s.count(x)`,
//! `len(s.split())`, `s.split(x).length` and `s.toUpperCase()`/`s.toLowerCase()`.

use core::ops::Range;

use abi::Value;
use objects::descr::{self, NativeEntry};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Gc, PyResult, Rt};
use vm::js_runtime::JsLeaf;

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
    let Some(length) = planned_length(rec, separator_str, parts, helpers::JOIN_MAX + 1) else {
        return Ok(false);
    };
    if list.is_some() && !loop_invariant(rec, insn.b + 1)? {
        return Ok(false);
    }
    let target = value_ref(rec, callee_slot)?;
    calls::guard_identity(rec, target, callee)?;
    let sep = rec.get(insn.b)?;
    calls::guard_identity(rec, sep, separator)?;
    let seq = rec.get(insn.b + 1)?;
    if list.is_some() {
        guard_items(rec, seq, parts)?;
    } else {
        // A tuple is immutable; its identity proves both shape and all element identities.
        calls::guard_identity(rec, seq, items)?;
    }
    let result = planned_result(rec, length, |rt| string::join_parts(rt, separator_str, parts))?;
    rec.set(insn.a, result);
    Ok(true)
}

/// The length of joining `parts` with `separator` when the plan's bounds admit them: from
/// `fewest` to [`MAX_PARTS`] exact strs, at most [`MAX_POINTS`] code points, no allocation
/// observer.
fn planned_length(
    rec: &Recorder,
    separator: Gc<Str>,
    parts: &[Value],
    fewest: usize,
) -> Option<usize> {
    if !(fewest..=MAX_PARTS).contains(&parts.len()) || runtime(rec).heap().alloc_observed() {
        return None;
    }
    let mut length = string::len(separator).saturating_mul(parts.len() - 1);
    for &part in parts {
        length = length.saturating_add(string::len(Gc::<Str>::exact(part)?));
        if length > MAX_POINTS {
            return None;
        }
    }
    Some(length)
}

/// Whether the list in `slot` is one the plan pays for: the same contents come round each
/// iteration only for a list the loop frame holds across iterations, in a root loop. A side,
/// entry or continuation trace (or a list made in the trace) would grow one side trace per
/// distinct contents, each a full compare that fails for every other.
fn loop_invariant(rec: &mut Recorder, slot: usize) -> RecResult<bool> {
    let seq = rec.get_val(slot)?;
    Ok(!seq.is_const()
        && rec.ir().op(seq) == IrOp::SLOAD
        && rec.frames.is_empty()
        && !(rec.side || rec.entry || rec.stitch))
}

/// Guards that the list `seq` holds exactly `parts`: the identity of every item, and so
/// their count. A JavaScript hole reads as `undefined`, never one of the strs.
fn guard_items(rec: &mut Recorder, seq: IrRef, parts: &[Value]) -> RecResult<()> {
    let rt = runtime_mut(rec);
    let witness = tuple::from_slice(rt, parts).map_err(|_| {
        rt.clear_exception();
        Abort("join witness allocation")
    })?;
    let witness = rec.kobj(witness)?;
    let matches = helpers::call(rec, helpers::LIST_ITEMS_MATCH, &[seq, witness])?;
    let one = rec.ki64(1)?;
    rec.guard(IrOp::EQ, matches, one)
}

/// The result of a guarded plan of `length` code points: the canonical empty str, else a
/// `NEWSTR` of the str `template` builds now, behind the allocation-observer guard.
fn planned_result(
    rec: &mut Recorder,
    length: usize,
    template: impl FnOnce(&mut Rt) -> PyResult<Value>,
) -> RecResult<IrRef> {
    if length == 0 {
        return rec.kobj(runtime(rec).shared().consts.empty_str);
    }
    helpers::guard_unobserved_allocs(rec)?;
    let rt = runtime_mut(rec);
    let template = template(rt).map_err(|_| {
        rt.clear_exception();
        Abort("join template allocation")
    })?;
    let template = rec.kobj(template)?;
    rec.emit(IrOp::NEWSTR, IrType::STR.guarded(), template.0, 0)
}

/// JavaScript `items.join(separator)` through its leaf (the callee and its definition
/// guarded by the caller) under the same plan, when the call is the runtime's no-callback
/// case: an exact array without holes of two or more exact strs, the separator a str or
/// absent (`","`). `None` leaves the leaf call.
pub(super) fn js_record(
    rec: &mut Recorder,
    recv_slot: usize,
    mut args: Range<usize>,
) -> RecResult<Option<IrRef>> {
    let Some(items) = Gc::<List>::exact(rec.value(recv_slot)).filter(|&items| !list::has_holes(items))
    else {
        return Ok(None);
    };
    let sep_slot = args.next();
    let separator = match sep_slot {
        Some(slot) => rec.value(slot),
        None => {
            let rt = runtime_mut(rec);
            let Ok(comma) = objects::intern::intern_str(rt, ",") else {
                rt.clear_exception();
                return Ok(None);
            };
            comma
        }
    };
    let Some(separator_str) = Gc::<Str>::exact(separator) else {
        return Ok(None);
    };
    // SAFETY: as in `record`; the receiver's slot roots the items.
    let parts = unsafe { list::items_slice(&items) };
    let Some(length) = planned_length(rec, separator_str, parts, 2) else {
        return Ok(None);
    };
    if !loop_invariant(rec, recv_slot)? {
        return Ok(None);
    }
    if let Some(slot) = sep_slot {
        let sep = rec.get(slot)?;
        calls::guard_identity(rec, sep, separator)?;
    }
    let seq = rec.get(recv_slot)?;
    guard_items(rec, seq, parts)?;
    planned_result(rec, length, |rt| string::join_utf16(rt, separator_str, parts)).map(Some)
}

/// JavaScript `text.toUpperCase()`/`text.toLowerCase()` through its leaf when the trace
/// fixes the content of `text` (`this`): the conversion, a function of content alone, is
/// done now. An unchanged string is the receiver itself, as the method returns it; another
/// result is a `NEWSTR`. `None` leaves the leaf call.
pub(super) fn js_case(rec: &mut Recorder, leaf: JsLeaf, this: IrRef) -> RecResult<Option<IrRef>> {
    let upper = match leaf {
        JsLeaf::StringUpper => true,
        JsLeaf::StringLower => false,
        _ => return Ok(None),
    };
    let Some(text) = known_text(rec, this).filter(|&text| string::len(text) <= MAX_POINTS) else {
        return Ok(None);
    };
    if runtime(rec).heap().alloc_observed() {
        return Ok(None);
    }
    let rt = runtime_mut(rec);
    let converted = string::change_case(rt, text, upper).map_err(|_| {
        rt.clear_exception();
        Abort("case template allocation")
    })?;
    if Gc::<Str>::exact(converted) == Some(text) {
        return Ok(Some(this));
    }
    let length = Gc::<Str>::exact(converted).map_or(0, string::len);
    planned_result(rec, length, |_| Ok(converted)).map(Some)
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
