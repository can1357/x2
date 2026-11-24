//! `EventEmitter.prototype.emit` from a JS call site (ADR 0200), recorded as the interpreter
//! runs it (`vm::emit`): a listener that runs as a `CONT_EMIT` frame is inlined under
//! guards on the callee's identity, the receiver's type (its `_events` inline slot or instance dict entry), the
//! `_events` table's type and key layout, the event's identity and the listener's
//! identity, as a `map` step's function is (`AboveResult::Emit`). A call the interpreter
//! answers natively stays a generic step; an array of listeners, which the interpreter walks
//! on the emitting stack, ends the recording.

use abi::Value;
use objects::attrs::LoadPlan;

use super::super::access::{self, guard_type_is, heap_ref, runtime, runtime_mut, value_ref};
use super::super::{Abort, AboveResult, Insn, RecResult, Recorder};
use super::guard_identity;

/// Records `insn`, a `CALL_METHOD` of the built-in `emit` (`callee`, in `callee_slot`) on
/// `receiver`. `false`, with nothing emitted, when the interpreter runs the native body.
///
/// # Errors
/// An abort for what the trace cannot follow (an array of listeners, a wide call, a
/// receiver whose `_events` is not an own data property).
pub(super) fn record(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    receiver: Value,
) -> RecResult<bool> {
    let event = rec.value(insn.b + 1);
    // SAFETY: the recording stops the interpreter between two instructions, its frame
    // published; the decision is the one the interpreter takes at this call.
    let found = unsafe { vm::emit::find(runtime_mut(rec), receiver, event, None) };
    let Some(found) = found else {
        return Ok(false);
    };
    let Some(listener) = found.listener else {
        return Err(Abort("emit of a listener array"));
    };
    // The continuation re-reads the call at the return pc minus two: narrow only.
    if insn.next != insn.pc + 2 {
        return Err(Abort("wide emit call"));
    }
    let rt = runtime_mut(rec);
    if vm::js_runtime::uses_instance_descriptors(rt, receiver) {
        return Err(Abort("emit receiver with own descriptors"));
    }
    let key = vm::emit::events_key(rt).ok_or(Abort("emit without the _events key"))?;
    let plan = match objects::attrs::probe_load(rt, receiver, key) {
        Ok(plan @ (LoadPlan::InlineValue { .. } | LoadPlan::DictValue { .. })) => plan,
        Ok(_) => return Err(Abort("emit receiver without an own _events")),
        Err(_) => {
            rt.clear_exception();
            return Err(Abort("emit receiver without an own _events"));
        }
    };
    let table = vm::js_runtime::exact_property_dict(runtime(rec), found.events)
        .ok_or(Abort("emit _events is not plain storage"))?;
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    let object = heap_ref(rec, insn.b)?.ok_or(Abort("emit receiver"))?;
    let events = match plan {
        LoadPlan::InlineValue { type_version, index } => {
            access::inline_load(rec, object, receiver, type_version, index)?
        }
        LoadPlan::DictValue { type_version, .. } => {
            access::namespace_load(rec, object, receiver, type_version, key)?
        }
        _ => unreachable!("an own _events"),
    };
    if !rec.ir().ty(events).is_heap() {
        return Err(Abort("emit _events loaded untyped"));
    }
    guard_type_is(rec, events, runtime(rec).type_of(found.events))?;
    let event_ref = value_ref(rec, insn.b + 1)?;
    guard_identity(rec, event_ref, event)?;
    let handler = access::dict_own_get_at(rec, events, table, event, None)?;
    guard_identity(rec, handler, found.handler)?;
    let mut args = Vec::with_capacity(listener.arity);
    if listener.this {
        args.push(object);
    }
    for slot in insn.b + 2..insn.b + 1 + insn.c {
        if args.len() == listener.arity {
            break;
        }
        args.push(value_ref(rec, slot)?);
    }
    while args.len() < listener.arity {
        args.push(rec.constant(Value::UNDEFINED)?);
    }
    rec.push_above_frame(
        found.handler,
        &args,
        AboveResult::Emit { dst: insn.a, flags: vm::frame::CONT_EMIT },
    )?;
    Ok(true)
}
