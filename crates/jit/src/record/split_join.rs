//! Split then join is a replace (SpiderMonkey's `MArrayJoin::foldsTo`): Python
//! `sep.join(s.split(old))` and JavaScript `s.split(old).join(sep)` with a nonempty literal
//! `old` equal `s.replace(old, sep)`, so neither the list nor its pieces are built. As in
//! `split_count.rs` the split is recorded as an ordinary call first and only the consuming
//! `join` replaces the group's IR, after proving every intermediate write dies there; the
//! replacement's exits resume at the split.

use abi::{Kind, Op, Value};
use objects::descr::{self, NativeEntry};
use objects::dict;
use objects::string::{self, Str};
use objects::{BuiltinType, Gc, mro};
use vm::js_runtime::{self, JsLeaf};

use super::access::{self, runtime, runtime_mut, value_ref};
use super::{Group, Insn, RecResult, Recorder, calls, decode};
use crate::helpers;
use crate::ir::{IrOp, IrRef};

/// The join separator of a fused group.
#[derive(Clone, Copy)]
enum By {
    /// Python: the exact str receiver of `str.join`, staged before the split.
    Receiver,
    /// JavaScript `join()`: the interned `","`.
    Comma(Value),
    /// JavaScript `join(b)` staged by `MOVE` from this slot, which the group does not write.
    Slot(usize),
    /// JavaScript `join(b)` staged by `LOAD_CONST`.
    Const(Value),
}

/// A split whose result only a builtin join may consume.
pub(super) struct Candidate {
    /// The state before the split's helper call, after its callee and operand guards.
    group: Group,
    text: IrRef,
    old: IrRef,
    /// The `str.replace` descriptor the fused helper calls.
    replace: Value,
    /// The `join` callee the consumer must still call.
    join: Value,
    by: By,
    /// The join call, the recorder's instruction count there and the generic steps so far.
    at: u32,
    count: u32,
    callgs: u32,
}

/// The unbound `str.replace` descriptor (of the immutable builtin type).
fn replace_descriptor(rec: &Recorder) -> Option<Value> {
    let rt = runtime_mut(rec);
    let Ok(name) = objects::intern::intern_str(rt, "replace") else {
        rt.clear_exception();
        return None;
    };
    let ty = rt.ty(BuiltinType::Str);
    let found = mro::lookup_cached(rt, ty, Gc::<Str>::exact(name)?)?;
    matches!(descr::native_entry(found), Some(NativeEntry::Unbound { def, owner })
        if def.name == "replace" && owner == ty)
    .then_some(found)
}

/// Whether no slot in `writes` is a local or read after `consumer`, except its own result.
fn dying(rec: &Recorder, writes: &[usize], consumer: &Insn) -> bool {
    let code = rec.code();
    let Some(after) = rec.live.index_of(consumer.next) else {
        return false;
    };
    writes.iter().all(|&slot| {
        slot >= code.nlocals() && (slot == consumer.a || !rec.live.contains(after, slot as u32))
    })
}

fn register(rec: &mut Recorder, insn: &Insn, parts: (IrRef, IrRef, Value), join: (Value, By, &Insn), distance: u32) {
    let (text, old, replace) = parts;
    let (callee, by, consumer) = join;
    rec.split_join = Some(Candidate {
        group: Group {
            start: rec.ir.nins(),
            slots: rec.slots.clone(),
            pc: insn.pc,
        },
        text,
        old,
        replace,
        join: callee,
        by,
        at: consumer.pc,
        count: rec.count + distance,
        callgs: rec.callgs,
    });
}

/// Python `str.split(old)` (one positional argument, exact strs `text` and `old` guarded by
/// the caller) directly consumed by `CALL_METHOD` of a staged exact-str `str.join`.
pub(super) fn producer(
    rec: &mut Recorder,
    insn: &Insn,
    callee: Value,
    text: IrRef,
    old: IrRef,
) -> RecResult<()> {
    if !rec.frames.is_empty() || rec.elided.is_some() || rec.snap_override.is_some() {
        return Ok(());
    }
    let rt = runtime(rec);
    let ty = rt.ty(BuiltinType::Str);
    if !matches!(descr::native_entry(callee), Some(NativeEntry::Unbound { def, owner })
        if def.name == "split" && owner == ty)
        || !Gc::<Str>::exact(rec.value(insn.b + 1)).is_some_and(|old| string::len(old) != 0)
        || rt.heap().alloc_observed()
    {
        return Ok(());
    }
    let code = rec.code();
    let Some(join) = decode(code, insn.next) else {
        return Ok(());
    };
    if join.op != Op::CALL_METHOD
        || join.c != 1
        || join.b + 1 != insn.a
        || !code.call_kwnames(join.x as usize).is_none()
    {
        return Ok(());
    }
    let Some(callee_slot) = join.b.checked_sub(2) else {
        return Ok(());
    };
    let target = rec.value(callee_slot);
    // Consult only a staged (and therefore rooted) callee and separator.
    let staged = rec.live.index_of(insn.pc).is_some_and(|before| {
        rec.live.contains(before, callee_slot as u32) && rec.live.contains(before, join.b as u32)
    });
    if !staged
        || !dying(rec, &[insn.a], &join)
        || Gc::<Str>::exact(rec.value(join.b)).is_none()
        || !matches!(descr::native_entry(target), Some(NativeEntry::Unbound { def, owner })
            if def.name == "join" && owner == ty)
    {
        return Ok(());
    }
    let Some(replace) = replace_descriptor(rec) else {
        return Ok(());
    };
    register(rec, insn, (text, old, replace), (target, By::Receiver, &join), 1);
    Ok(())
}

/// Emit the guards of the `join` lookup on a fresh array (no own properties): the unpatched
/// builtin on `Array.prototype`, as the property recorder's constant-key prototype hit pins
/// it. `None` when that lookup is not so provable (nothing to fuse).
fn guard_array_join(rec: &mut Recorder, name: Value) -> RecResult<Option<Value>> {
    let rt = runtime(rec);
    // SAFETY: recorded frames always belong to this runtime's live VM.
    let proto = js_runtime::array_proto(unsafe { vm::VmThread::from_rt_ref(rt) });
    let Some(map) = js_runtime::exact_js_dict(rt, proto) else {
        return Ok(None);
    };
    let Some(Some(join)) = dict::lookup_fast(rt, map, name) else {
        return Ok(None);
    };
    if JsLeaf::of(join) != Some(JsLeaf::ArrayJoin) {
        return Ok(None);
    }
    let receiver = rec.kobj(proto)?;
    let value = if dict::metadata(map).is_some() {
        if js_runtime::descriptor_table(rt, map, None).is_none()
            || !access::guard_descriptor_table(rec, receiver, map)?
        {
            return Ok(None);
        }
        let Some(value) = access::dict_versioned_get(rec, receiver, map, name)? else {
            return Ok(None);
        };
        value
    } else {
        access::dict_own_get_at(rec, receiver, map, name, None)?
    };
    super::js::guard_method_callee(rec, value, join)?;
    Ok(Some(join))
}

/// JavaScript `s.split(old)` (exactly one argument, `this` and `old` its operand refs)
/// followed by `JS_LOAD_METHOD .join` on the result, at most one `MOVE`/`LOAD_CONST` of the
/// separator, and `CALL_METHOD` with zero or one argument. `s` and `old` must be Latin-1,
/// where a literal code-point search agrees with UTF-16 units.
pub(super) fn js_producer(rec: &mut Recorder, insn: &Insn, this: IrRef, old: IrRef) -> RecResult<()> {
    let narrow = |value: Value| Gc::<Str>::exact(value).filter(|text| string::narrow_units(text).is_some());
    if insn.op != Op::CALL_METHOD
        || insn.c != 1
        || !rec.frames.is_empty()
        || rec.elided.is_some()
        || rec.snap_override.is_some()
        || runtime(rec).heap().alloc_observed()
        || narrow(rec.value(insn.b)).is_none()
        || !narrow(rec.value(insn.b + 1)).is_some_and(|old| string::len(old) != 0)
    {
        return Ok(());
    }
    let code = rec.code();
    let Some(load) = decode(code, insn.next) else {
        return Ok(());
    };
    let Some(name) = code.attr_sites().get(load.c).map(|site| site.name) else {
        return Ok(());
    };
    if load.op != Op::JS_LOAD_METHOD
        || load.b != insn.a
        || load.a + 2 != insn.a
        || !Gc::<Str>::exact(name).is_some_and(|name| string::narrow_units(&name) == Some(b"join".as_slice()))
    {
        return Ok(());
    }
    let Some(mut join) = decode(code, load.next) else {
        return Ok(());
    };
    let mut by = None;
    let mut distance = 2;
    if join.op != Op::CALL_METHOD {
        let staged = join;
        let Some(next) = decode(code, staged.next) else {
            return Ok(());
        };
        by = match staged.op {
            Op::MOVE if staged.a == insn.a + 1 => {
                let source = staged.d as usize;
                (source != insn.a && source != load.a && source != staged.a).then_some(By::Slot(source))
            }
            Op::LOAD_CONST if staged.a == insn.a + 1 => {
                code.consts().get(staged.d as usize).map(|&value| By::Const(value))
            }
            _ => None,
        };
        if by.is_none() {
            return Ok(());
        }
        join = next;
        distance = 3;
    }
    let writes = [insn.a, load.a, insn.a + 1];
    let writes = if by.is_some() { &writes[..] } else { &writes[..2] };
    if join.op != Op::CALL_METHOD
        || join.b != insn.a
        || join.c != usize::from(by.is_some())
        || !code.call_kwnames(join.x as usize).is_none()
        || !dying(rec, writes, &join)
    {
        return Ok(());
    }
    let by = match by {
        Some(by) => by,
        None => {
            let rt = runtime_mut(rec);
            let Ok(comma) = objects::intern::intern_str(rt, ",") else {
                rt.clear_exception();
                return Ok(());
            };
            By::Comma(comma)
        }
    };
    let Some(replace) = replace_descriptor(rec) else {
        return Ok(());
    };
    // The dropped `JS_LOAD_METHOD` proved this; the replacement keeps its proof.
    let Some(target) = guard_array_join(rec, name)? else {
        return Ok(());
    };
    register(rec, insn, (this, old, replace), (target, by, &join), distance);
    Ok(())
}

/// Commit a complete group at its join (`CALL_METHOD`); partial traces retain the split.
pub(super) fn consume(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
) -> RecResult<bool> {
    let Some(plan) = rec.split_join.take() else {
        return Ok(false);
    };
    let python = matches!(plan.by, By::Receiver);
    let fits = |value: Value| {
        Gc::<Str>::exact(value).is_some_and(|text| python || string::narrow_units(&text).is_some())
    };
    let separator = match plan.by {
        By::Receiver => fits(rec.value(insn.b)),
        By::Comma(_) => true,
        By::Slot(_) | By::Const(_) => fits(rec.value(insn.b + 1)),
    };
    if !rec.frames.is_empty()
        || insn.pc != plan.at
        || rec.count != plan.count
        || rec.callgs != plan.callgs
        || callee != plan.join
        || !rec.value(insn.b + usize::from(python)).is_kind(Kind::List)
        || !separator
    {
        return Ok(false);
    }
    rec.ir.rollback(plan.group.start);
    rec.slots.clone_from(&plan.group.slots);
    rec.insn_slots.clone_from(&plan.group.slots);
    rec.insn_start = plan.group.start;
    rec.pc = plan.group.pc;
    rec.fused = Some(plan.group);
    rec.fresh = None;
    rec.needsnap = true;
    let by = match plan.by {
        By::Receiver => {
            let target = value_ref(rec, callee_slot)?;
            calls::guard_identity(rec, target, callee)?;
            rec.get(insn.b)?
        }
        By::Comma(comma) => rec.kobj(comma)?,
        By::Slot(slot) => value_ref(rec, slot)?,
        By::Const(value) => rec.constant(value)?,
    };
    // Neither the list nor its pieces are allocated: exit at the split while an observer is
    // installed.
    helpers::guard_unobserved_allocs(rec)?;
    let replace = rec.kobj(plan.replace)?;
    let units = rec.ki64(i64::from(!python))?;
    let result = helpers::call(
        rec,
        helpers::STR_SPLIT_JOIN,
        &[replace, plan.text, plan.old, by, units],
    )?;
    let missing = rec.kval(Value::MISSING)?;
    rec.guard(IrOp::NE, result, missing)?;
    rec.pc = insn.pc;
    rec.needsnap = true;
    rec.set(insn.a, result);
    Ok(true)
}
