//! `map.keys().next().value` and the Map/Set values variants. Record both ordinary
//! calls until the property read: a partial trace must leave real objects in the frame.
//! The three instructions may run in an inlined frame (a method's body); they all stay in it.

use abi::{Op, Value};
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{Gc, MethodDef};
use vm::js_runtime;

use super::{Group, Insn, RecResult, Recorder, access, calls, case_eq, decode};
use crate::helpers;
use crate::ir::IrRef;

/// The actual data slot from which the branded `next` call was acquired. Both the
/// prototype and the original builtin are permanently rooted by the iterator family.
struct Next {
    proto: Gc<Dict>,
    index: u32,
    version: u32,
    function: Value,
    def: &'static MethodDef,
}

pub(super) struct Candidate {
    group: Group,
    table: IrRef,
    values: bool,
    /// Whether the table was empty when the producer recorded (nothing changes it before the
    /// property read): the trace guards that and yields `undefined`.
    empty: bool,
    method_name: Value,
    at: u32,
    count: u32,
    callgs: u32,
    /// Inlined frames when the producer recorded: the three instructions stay in its frame.
    depth: usize,
    next: Option<Next>,
}

/// The producer callee, its definition, receiver and private table are already guarded;
/// `empty` is whether the table is empty now.
pub(super) fn producer(rec: &mut Recorder, insn: &Insn, table: IrRef, values: bool, empty: bool) {
    if insn.op != Op::CALL_METHOD || insn.c != 0
        || rec.elided.is_some() || rec.snap_override.is_some() || access::runtime(rec).heap().alloc_observed()
    {
        return;
    }
    let code = rec.code();
    let Some(load) = decode(code, insn.next) else { return };
    let Some(step) = decode(code, load.next) else { return };
    let Some(get) = decode(code, step.next) else { return };
    if load.op != Op::JS_LOAD_METHOD || load.b != insn.a || step.op != Op::CALL_METHOD
        || step.b != load.a + 2 || step.c != 0 || !code.call_kwnames(step.x as usize).is_none()
        || get.op != Op::JS_GET_PROP || get.b != step.a
    {
        return;
    }
    // collection_next_slot checks the lookup name against the intrinsic `next` name.
    let Some(method_name) = code.attr_sites().get(load.c).map(|site| site.name) else { return };
    let Some(name) = code.attr_sites().get(get.c).and_then(|site| Gc::<Str>::exact(site.name)) else { return };
    if string::narrow_units(&name) != Some(b"value".as_slice())
        || !case_eq::writes_die(rec, &get, Some(get.a), None, &[insn.a, load.a, step.b, step.a])
    {
        return;
    }
    rec.iter_first = Some(Candidate {
        group: Group { start: rec.ir.nins(), slots: rec.slots.clone(), pc: insn.pc },
        table, values, empty, method_name, at: get.pc, count: rec.count + 3, callgs: rec.callgs,
        depth: rec.frames.len(), next: None,
    });
}

/// Called only for the native `next` whose definition matches the actual receiver's brand.
pub(super) fn observe_step(rec: &mut Recorder, insn: &Insn, iterator: Value, callee: Value, def: &'static MethodDef) {
    let Some(plan) = &rec.iter_first else { return };
    if insn.next != plan.at || rec.count + 1 != plan.count || rec.callgs != plan.callgs
        || rec.frames.len() != plan.depth
    {
        return;
    }
    let Some((proto, index, function)) = js_runtime::collection_next_slot(access::runtime(rec), iterator, plan.method_name)
        else { return };
    let version = dict::keys_version(access::runtime_mut(rec), proto);
    if function == callee && version != 0 {
        rec.iter_first.as_mut().expect("checked producer").next = Some(Next { proto, index, version, function, def });
    }
}

pub(super) fn consume(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let Some(plan) = rec.iter_first.take() else { return Ok(false) };
    let Some(next) = plan.next else { return Ok(false) };
    if insn.pc != plan.at || rec.count != plan.count || rec.callgs != plan.callgs
        || rec.frames.len() != plan.depth || dict::keys_version(access::runtime_mut(rec), next.proto) != next.version
    {
        return Ok(false);
    }
    case_eq::restart(rec, plan.group);
    helpers::guard_unobserved_allocs(rec)?;
    // The builtin producer always makes a fresh branded iterator, with no own properties
    // or reparenting. The public prototype is mutable, including same-slot overwrites.
    let live = access::versioned_entry(rec, next.proto, next.version, next.index)?;
    let function = calls::guard_identity(rec, live, next.function)?;
    calls::guard_definition(rec, function, next.def)?;
    // The branded step creates an ordinary result with its own data property `value`,
    // even on exhaustion. No inherited getter or separately observable result exists.
    let first = access::js_table_first(rec, plan.table, plan.values, plan.empty)?;
    rec.pc = insn.pc;
    rec.needsnap = true;
    rec.set(insn.a, first);
    Ok(true)
}
