//! Recording of calls (jit-ir.md §3.5): a whitelist of leaf builtins becomes IR or a helper
//! call behind a callee identity guard; an exact Python function called positionally is
//! inlined (Phase 14: guards and argument binding here, the frame in the recorder core);
//! every other call runs through `CALLG` or, for Python callees the binder must handle, ends
//! the recording.
//!
//! The leaves, each only for the argument kinds whose result the IR computes exactly as the
//! builtin does:
//! - `len(x)` of an exact list, tuple or dict: the length field;
//! - `abs(x)` of an int (`ABS`, guarded against `INT_MIN`) or a float;
//! - `min(a, b)` / `max(a, b)` of two ints or two floats: `MIN`/`MAX` (first wins ties);
//! - `isinstance(x, C)` that holds by the MRO, `C` a class whose metaclass is `type`: the
//!   constant `True` behind the guards that fix `type(x)` and `C`;
//! - `math.sqrt` (`FPMATH`, behind `x >= 0`), `math.sin`/`math.cos` (the C library's, behind
//!   `|x| < inf`), `math.floor` (`FPMATH` + guarded `CONV flt→int`), of an int or a float;
//! - `range(...)` of one to three ints: the `range_new` helper;
//! - `list.append(x)` on an exact list: the `list_append` helper.

use core::ops::Range;

use abi::{Kind, ObjKind, Op, Value};
use objects::descr::{self, BoundMethod, NativeEntry, NativeFunction};
use objects::dict;
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Gc, Name, Rt, Slot, Type, TypeFlags, list, mro};
use vm::function::{Function, NO_FAST_ARITY};
use vm::generator::AnyGen;
use vm::module::{self, Module};

use super::access::{
    aref, guard_type_is, guard_type_version, heap_ref, ki64, kval, runtime, value_ref,
};
use super::{Abort, AboveResult, Insn, RecResult, Recorder, access, generic, iter};
use crate::helpers::{self, ir_ok};
use crate::ir::ops::{FPM_FLOOR, FPM_SQRT, conv_mode};
use crate::ir::{Field, IrOp, IrRef, IrType};

/// A whitelisted builtin.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Leaf {
    /// `builtins.len`.
    Len,
    /// `builtins.abs`.
    Abs,
    /// `builtins.min`.
    Min,
    /// `builtins.max`.
    Max,
    /// `builtins.isinstance`.
    IsInstance,
    /// `math.sqrt`.
    Sqrt,
    /// `math.sin`.
    Sin,
    /// `math.cos`.
    Cos,
    /// `math.floor`.
    Floor,
    /// The `range` class.
    Range,
    /// `builtins.ord`.
    Ord,
    /// `builtins.iter` of one builtin container.
    Iter,
}

/// `CALL`/`CALL_KW A, B, C`: callee `R[B-2]`, arguments `R[B..B+C]`. An exact Python
/// function called positionally is inlined ([`inline_python`]); keyword calls of one end the
/// recording; keyword calls are never leaves.
pub(super) fn call(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let Some(callee_slot) = insn.b.checked_sub(2) else {
        return generic::callg(rec, insn);
    };
    let callee = rec.value(callee_slot);
    if insn.op == Op::CALL && insn.c == 1 && is_builtin(runtime(rec), callee, "next") {
        // `next(it)` of a leaf iterator with an item: the loop's own inline step.
        let iterator = rec.value(insn.b);
        let leaf = iter::leaf_iterator(runtime(rec), iterator);
        if leaf {
            let callee_ref = value_ref(rec, callee_slot)?;
            guard_identity(rec, callee_ref, callee)?;
            if iter::next_leaf(rec, insn, iterator)? {
                return Ok(());
            }
        }
    }
    if Gc::<Function>::exact(callee).is_some() {
        if insn.op == Op::CALL_KW {
            return inline_keywords(rec, insn, callee_slot, callee);
        }
        if insn.op != Op::CALL {
            return refused("call into Python: call form");
        }
        return inline_python(rec, insn, callee_slot, callee, insn.b, insn.c);
    }
    if let Some(method) = Gc::<BoundMethod>::downcast(callee)
        && Gc::<Function>::exact(method.function()).is_some()
    {
        if insn.op != Op::CALL {
            return refused("call into Python: keyword call of a bound method");
        }
        return bound_call(rec, callee_slot, method, insn.b, insn.c);
    }
    if insn.op != Op::CALL {
        return other_call(rec, insn, callee);
    }
    if let Some((class, init)) = class_plan(rec, insn, callee) {
        return class_call(rec, insn, callee_slot, class, init);
    }
    call_leaf(rec, insn, callee_slot, insn.b..insn.b + insn.c)
}

/// The value slot `slot` holds as the trace sees it: the constant the slot map holds for it
/// (a lowering may leave a window in another, equivalent shape than the interpreter's: a
/// classmethod's function and class where the interpreter has a bound method and
/// `NO_SELF`), else the runtime value.
fn slot_value(rec: &mut Recorder, slot: usize) -> RecResult<Value> {
    let r = value_ref(rec, slot)?;
    Ok(rec
        .ir()
        .const_bits(r)
        .map_or_else(|| rec.value(slot), Value::from_bits))
}

/// `CALL_METHOD A, B, C` after `LOAD_METHOD B-2`: with `NO_SELF` in `R[B]`, a plain call of
/// `R[B-2]` with `R[B+1..B+1+C]`; with a receiver, the receiver comes first. An exact Python
/// function is inlined; with a receiver, `list.append` on an exact list is a leaf.
pub(super) fn call_method(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let Some(callee_slot) = insn.b.checked_sub(2) else {
        return generic::callg(rec, insn);
    };
    let callee = slot_value(rec, callee_slot)?;
    let receiver = slot_value(rec, insn.b)?;
    // The typed read guards the window's shape: `NO_SELF` (a constant after
    // `LOAD_METHOD_MODULE`) or a receiver of its kind.
    rec.get(insn.b)?;
    if Gc::<Function>::exact(callee).is_some() {
        let no_self = receiver.is_no_self();
        let window = insn.b + usize::from(no_self);
        let given = insn.c + usize::from(!no_self);
        return inline_python(rec, insn, callee_slot, callee, window, given);
    }
    if receiver.is_no_self() {
        let first = insn.b + 1;
        if let Some(method) = Gc::<BoundMethod>::downcast(callee)
            && Gc::<Function>::exact(method.function()).is_some()
        {
            return bound_call(rec, callee_slot, method, first, insn.c);
        }
        return call_leaf(rec, insn, callee_slot, first..first + insn.c);
    }
    if (1..=2).contains(&insn.c) && is_dict_get(runtime(rec), callee, receiver) {
        return dict_get(rec, insn, callee_slot);
    }
    if insn.c == 1 && is_str_join(runtime(rec), callee, receiver, rec.value(insn.b + 1)) {
        let callee_ref = value_ref(rec, callee_slot)?;
        guard_identity(rec, callee_ref, callee)?;
        let separator = rec.get(insn.b)?;
        let items = rec.get(insn.b + 1)?;
        if let Some(parts) = access::tuple_items(rec, items).filter(|parts| parts.len() <= 3) {
            // A tuple this trace built: its items passed directly, the tuple sunk.
            let none = kval(rec, Value::NONE)?;
            let mut refs = [none; 3];
            for (target, &part) in refs.iter_mut().zip(&parts) {
                *target = part;
            }
            let count = ki64(rec, i64::try_from(parts.len()).unwrap_or(0))?;
            let [i0, i1, i2] = refs;
            let joined = helpers::call(
                rec,
                helpers::STR_JOIN_ITEMS,
                &[separator, count, i0, i1, i2],
            )?;
            let unbound = kval(rec, Value::UNBOUND)?;
            rec.guard(IrOp::NE, joined, unbound)?;
            rec.set(insn.a, joined);
            return Ok(());
        }
        let joined = helpers::call(rec, helpers::STR_JOIN, &[separator, items])?;
        let missing = kval(rec, Value::MISSING)?;
        rec.guard(IrOp::NE, joined, missing)?;
        rec.set(insn.a, joined);
        return Ok(());
    }
    let append = insn.c == 1
        && receiver.is_kind(Kind::List)
        && matches!(descr::native_entry(callee), Some(NativeEntry::Unbound { def, .. }) if list::is_append(def));
    if !append {
        if let Some(missing_ok) = set_removal(runtime(rec), callee, receiver, insn) {
            return set_remove(rec, insn, callee_slot, callee, missing_ok);
        }
        if native_method_leaf(runtime(rec), callee, receiver, rec, insn) {
            return native_method(rec, insn, callee_slot, callee);
        }
        return other_call(rec, insn, callee);
    }
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    let items = rec.get(insn.b)?;
    let item = value_ref(rec, insn.b + 1)?;
    access::append(rec, receiver, items, item)?;
    rec.set(insn.a, IrRef::NONE);
    Ok(())
}

/// The classes `isinstance(x, class_value)` tests without Python: a class whose metaclass is
/// exactly `type` (no `__instancecheck__`), or an exact tuple of one to four such classes.
fn isinstance_classes(rt: &Rt, class_value: Value) -> Option<Vec<Gc<Type>>> {
    let plain = |value: Value| {
        Gc::<Type>::downcast(value).filter(|_| rt.type_of(value) == rt.ty(BuiltinType::Type))
    };
    if let Some(class) = plain(class_value) {
        return Some(vec![class]);
    }
    let items = Gc::<Tuple>::exact(class_value)?;
    let items = tuple::as_slice(&items);
    if items.is_empty() || items.len() > 4 {
        return None;
    }
    items.iter().map(|&item| plain(item)).collect()
}

/// `Some(missing_ok)` when the `CALL_METHOD` `insn` is `set.remove(key)` (`false`) or
/// `set.discard(key)` (`true`) on an exact set.
fn set_removal(rt: &Rt, callee: Value, receiver: Value, insn: &Insn) -> Option<bool> {
    let Some(NativeEntry::Unbound { def, owner }) = descr::native_entry(callee) else {
        return None;
    };
    let set_type = rt.ty(BuiltinType::Set);
    if insn.c != 1 || owner != set_type || !rt.is_exact(receiver, BuiltinType::Set) {
        return None;
    }
    match def.name {
        "remove" => Some(false),
        "discard" => Some(true),
        _ => None,
    }
}

/// A [`set_removal`] call: the callee's identity guarded, the `set_remove` helper on the
/// receiver (its exact type checked by the helper) and an `UNBOUND` guard (a probe that
/// needs Python, or `remove`'s absent key, exits before anything changed), `None` to A.
fn set_remove(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    missing_ok: bool,
) -> RecResult<()> {
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    let target = value_ref(rec, insn.b)?;
    let key = value_ref(rec, insn.b + 1)?;
    let flag = ki64(rec, i64::from(missing_ok))?;
    let done = helpers::call(rec, helpers::SET_REMOVE, &[target, key, flag])?;
    let unbound = kval(rec, Value::UNBOUND)?;
    rec.guard(IrOp::NE, done, unbound)?;
    rec.set(insn.a, IrRef::NONE);
    Ok(())
}

/// What a [`NATIVE_METHODS`] argument may be for the method to run without Python.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ArgRule {
    /// An int, float, str, bool or `None` (no `__index__`, `__eq__` or `__hash__` in
    /// Python).
    Plain,
    /// An exact list or tuple (iterated natively; its items are never called).
    Sequence,
    /// Anything (stored, never called).
    Any,
}

use ArgRule::{Any, Plain, Sequence};

/// The methods of exact builtin types a trace calls through the `native_method` helper: the
/// owner, the name, the fewest arguments and each argument's rule. Their arguments, guarded
/// by kind, keep them free of Python (no comparisons, hashes or iteration of user objects).
const NATIVE_METHODS: &[(BuiltinType, &str, usize, &[ArgRule])] = &[
    (BuiltinType::Str, "join", 1, &[Sequence]),
    (BuiltinType::Str, "startswith", 1, &[Plain, Plain, Plain]),
    (BuiltinType::Str, "endswith", 1, &[Plain, Plain, Plain]),
    (BuiltinType::Str, "split", 0, &[Plain, Plain]),
    (BuiltinType::Str, "rsplit", 0, &[Plain, Plain]),
    (BuiltinType::Str, "strip", 0, &[Plain]),
    (BuiltinType::Str, "lstrip", 0, &[Plain]),
    (BuiltinType::Str, "rstrip", 0, &[Plain]),
    (BuiltinType::Str, "lower", 0, &[]),
    (BuiltinType::Str, "upper", 0, &[]),
    (BuiltinType::Str, "replace", 2, &[Plain, Plain, Plain]),
    (BuiltinType::Str, "find", 1, &[Plain, Plain, Plain]),
    (BuiltinType::Str, "rfind", 1, &[Plain, Plain, Plain]),
    (BuiltinType::Str, "count", 1, &[Plain, Plain, Plain]),
    (BuiltinType::Str, "isdigit", 0, &[]),
    (BuiltinType::Str, "isalpha", 0, &[]),
    (BuiltinType::Str, "isspace", 0, &[]),
    (BuiltinType::Str, "isalnum", 0, &[]),
    (BuiltinType::Str, "zfill", 1, &[Plain]),
    (BuiltinType::Str, "ljust", 1, &[Plain, Plain]),
    (BuiltinType::Str, "rjust", 1, &[Plain, Plain]),
    (BuiltinType::List, "extend", 1, &[Sequence]),
    (BuiltinType::List, "pop", 0, &[Plain]),
    (BuiltinType::List, "insert", 2, &[Plain, Any]),
    (BuiltinType::List, "reverse", 0, &[]),
    (BuiltinType::List, "copy", 0, &[]),
    (BuiltinType::List, "clear", 0, &[]),
    (BuiltinType::Dict, "items", 0, &[]),
    (BuiltinType::Dict, "keys", 0, &[]),
    (BuiltinType::Dict, "values", 0, &[]),
    (BuiltinType::Dict, "copy", 0, &[]),
    (BuiltinType::Dict, "clear", 0, &[]),
];

/// The rules of `callee`'s [`NATIVE_METHODS`] row when it is the unbound method of its owner
/// called on an exact receiver of that type.
fn native_rules(rt: &Rt, callee: Value, receiver: Value) -> Option<(usize, &'static [ArgRule])> {
    let Some(NativeEntry::Unbound { def, owner }) = descr::native_entry(callee) else {
        return None;
    };
    NATIVE_METHODS
        .iter()
        .find_map(|&(ty, name, fewest, rules)| {
            let hit = def.name == name && owner == rt.ty(ty) && rt.is_exact(receiver, ty);
            hit.then_some((fewest, rules))
        })
}

/// Whether the `CALL_METHOD` `insn` (receiver in B) calls a [`NATIVE_METHODS`] method with
/// arguments its rules accept.
fn native_method_leaf(
    rt: &Rt,
    callee: Value,
    receiver: Value,
    rec: &Recorder,
    insn: &Insn,
) -> bool {
    let Some((fewest, rules)) = native_rules(rt, callee, receiver) else {
        return false;
    };
    let count = insn.c;
    count >= fewest
        && count <= rules.len().min(2)
        && rules[..count].iter().enumerate().all(|(index, &rule)| {
            let value = rec.value(insn.b + 1 + index);
            match rule {
                Plain => {
                    matches!(
                        value.kind(),
                        Kind::Int | Kind::Float | Kind::Str | Kind::Bool
                    ) || value.is_none()
                }
                Sequence => matches!(value.kind(), Kind::List | Kind::Tuple),
                Any => true,
            }
        })
}

/// A [`native_method_leaf`] call: the callee's identity, the receiver's kind and each
/// argument's kind guarded (`Any` arguments unguarded), then the `native_method` helper
/// (`ERRCHK`), its result to A.
fn native_method(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
) -> RecResult<()> {
    let receiver = rec.value(insn.b);
    let rules = native_rules(runtime(rec), callee, receiver).map_or(&[][..], |(_, rules)| rules);
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    let receiver = rec.get(insn.b)?;
    let none = kval(rec, Value::NONE)?;
    let mut args = [none; 2];
    for (index, &rule) in rules.iter().take(insn.c).enumerate() {
        let slot = insn.b + 1 + index;
        let value = rec.value(slot);
        args[index] = if rule == Any {
            value_ref(rec, slot)?
        } else if value.is_none() || value.is_kind(Kind::Bool) {
            // `None` and the bools are singletons: the value itself is the guard.
            let r = value_ref(rec, slot)?;
            let r = rec.boxed(r)?;
            let expected = kval(rec, value)?;
            rec.guard(IrOp::EQ, r, expected)?;
            r
        } else {
            rec.get(slot)?
        };
    }
    let callee_ref = rec.kobj(callee)?;
    let nargs = ir_ok(rec.ir().ki64(i64::try_from(insn.c).unwrap_or(0)))?;
    let result = helpers::call(
        rec,
        helpers::NATIVE_METHOD,
        &[callee_ref, nargs, receiver, args[0], args[1]],
    )?;
    rec.set(insn.a, result);
    Ok(())
}

/// The fast arity of `function` and the number of trailing defaults a positional call with
/// `given` values fills, when the call binds without the binder; `None` otherwise
/// (keyword-only or variadic parameters, too many or too few values).
fn binds_positionally(function: Gc<Function>, given: usize) -> Option<(usize, usize)> {
    let arity = function.fast_arity();
    if arity == NO_FAST_ARITY {
        return None;
    }
    let arity = usize::from(arity);
    let available = Gc::<Tuple>::exact(function.defaults()).map_or(0, tuple::len);
    let fill = arity.checked_sub(given).filter(|&fill| fill <= available)?;
    Some((arity, fill))
}

/// Binds the `fill` trailing defaults of the exact function `callee` after the `given` values
/// at `window`, as constants under a `func.version` guard (the version changes with
/// `__defaults__`).
fn bind_defaults(
    rec: &mut Recorder,
    callee: Value,
    window: usize,
    given: usize,
    fill: usize,
) -> RecResult<()> {
    let Some(function) = Gc::<Function>::exact(callee) else {
        return Err(Abort("defaults of a non-function"));
    };
    let Some(defaults) = Gc::<Tuple>::exact(function.defaults()).filter(|_| fill != 0) else {
        return Ok(());
    };
    let func = rec.kobj(callee)?;
    let loaded = rec.emit(IrOp::FLOAD, IrType::U32, func.0, Field::FuncVersion as u16)?;
    let expected = ir_ok(rec.ir().k32(IrType::U32, function.version()))?;
    rec.guard(IrOp::EQ, loaded, expected)?;
    let first = tuple::len(defaults) - fill;
    for index in 0..fill {
        let default = tuple::item_at(defaults, first + index).unwrap_or(Value::NONE);
        let constant = rec.constant(default)?;
        rec.set(window + given + index, constant);
    }
    Ok(())
}

/// Inlines the call of the exact Python function `callee` (in slot `callee_slot`) with the
/// `given` positional values at `window..window+given` of the current frame: the callee
/// identity guard, the trailing defaults ([`bind_defaults`]), then the callee frame
/// ([`Recorder::push_frame`]). A generator function's call (which only creates the
/// generator) runs through `CALLG`; a function the binder must handle is a refused call.
fn inline_python(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    window: usize,
    given: usize,
) -> RecResult<()> {
    let Some(function) = Gc::<Function>::exact(callee) else {
        return refused("call into Python: not a function");
    };
    if function.code().is_resumable() {
        return generic::callg(rec, insn);
    }
    let Some((arity, fill)) = binds_positionally(function, given) else {
        return refused("call into Python: binder signature");
    };
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    bind_defaults(rec, callee, window, given, fill)?;
    rec.push_frame(callee, window, arity)
}

/// Most keyword values a `CALL_KW` binds at recording.
const MAX_KEYWORDS: usize = 8;

/// The parameter slot of each keyword of `kwnames` in a call of `function` with `npos`
/// positional values, as the interpreter's `CALL_KW_PY_EXACT` plan binds them.
///
/// Plain positional-or-keyword parameters only (fast arity), each name a distinct parameter
/// past the positional values and not positional-only, defaults for every parameter left
/// over. `None` whenever the binder could raise or collect anything.
fn keyword_slots(function: Gc<Function>, kwnames: Value, npos: usize) -> Option<Vec<usize>> {
    let names = Gc::<Tuple>::exact(kwnames)?;
    let arity = function.fast_arity();
    let count = tuple::len(names);
    if arity == NO_FAST_ARITY || function.version() == 0 || count > MAX_KEYWORDS {
        return None;
    }
    let arity = usize::from(arity);
    if npos > arity {
        return None;
    }
    let code = function.code();
    let mut slots = Vec::with_capacity(count);
    for &keyword in tuple::as_slice(&names) {
        let key = Gc::<Str>::exact(keyword)?;
        let slot = (code.posonly()..arity).find(|&slot| {
            let name = code.slot_name(slot);
            name == keyword || Gc::<Str>::exact(name).is_some_and(|name| string::eq(name, key))
        })?;
        if slot < npos || slots.contains(&slot) {
            return None;
        }
        slots.push(slot);
    }
    let defaults = Gc::<Tuple>::exact(function.defaults()).map_or(0, tuple::len);
    let first_default = arity.saturating_sub(defaults);
    (npos..first_default)
        .all(|slot| slots.contains(&slot))
        .then_some(slots)
}

/// `CALL_KW A, B, C` of an exact Python function whose keywords bind without the binder
/// ([`keyword_slots`]), inlined in the interpreter's `CALL_KW_PY_EXACT` layout.
///
/// The callee identity and `func.version` are guarded (the version changes with `__code__`
/// and `__defaults__`); the positional values stay in place at B, every parameter from the
/// first keyword position on gets its default constant unless a keyword value goes there,
/// then the callee frame is entered at B.
fn inline_keywords(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
) -> RecResult<()> {
    let Some(function) = Gc::<Function>::exact(callee) else {
        return refused("call into Python: not a function");
    };
    let code = rec.code();
    let kwnames = code
        .call_sites()
        .get(insn.x as usize)
        .map(|site| site.kwnames);
    let count = kwnames.and_then(Gc::<Tuple>::exact).map_or(0, tuple::len);
    let Some(npos) = insn.c.checked_sub(count) else {
        return refused("call into Python: keyword count");
    };
    let plan = kwnames.and_then(|names| keyword_slots(function, names, npos));
    let Some(slots) = plan.filter(|_| !function.code().is_resumable()) else {
        return refused("call into Python: keyword binding");
    };
    let arity = usize::from(function.fast_arity());
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    let func = rec.kobj(callee)?;
    let loaded = rec.emit(IrOp::FLOAD, IrType::U32, func.0, Field::FuncVersion as u16)?;
    let expected = ir_ok(rec.ir().k32(IrType::U32, function.version()))?;
    rec.guard(IrOp::EQ, loaded, expected)?;
    let window = insn.b;
    let mut values = Vec::with_capacity(count);
    for slot in window + npos..window + insn.c {
        values.push(value_ref(rec, slot)?);
    }
    let defaults = Gc::<Tuple>::exact(function.defaults());
    let available = defaults.map_or(0, tuple::len);
    for slot in npos..arity {
        let default = defaults
            .filter(|_| slot + available >= arity)
            .and_then(|defaults| tuple::item_at(defaults, slot + available - arity));
        if let Some(default) = default {
            let constant = rec.constant(default)?;
            rec.set(window + slot, constant);
        }
    }
    for (value, slot) in values.into_iter().zip(slots) {
        rec.set(window + slot, value);
    }
    rec.push_frame(callee, window, arity)
}

/// The call of a bound `method` of an exact Python function (`m = obj.f` hoisted, or the
/// fresh method a classmethod's `LOAD_METHOD` makes) with the `count` values at
/// `first..first+count` (`CALL`: B; `CALL_METHOD` with `NO_SELF`: B+1): the method's exact type
/// and its `__func__` guarded (a method never changes either), its `__self__` loaded and
/// bound at `first` with the values shifted up one (the interpreter's `Receiver::Shift`),
/// the defaults, then the function's frame at `first`.
fn bound_call(
    rec: &mut Recorder,
    callee_slot: usize,
    method: Gc<BoundMethod>,
    first: usize,
    count: usize,
) -> RecResult<()> {
    let callee = method.function();
    let Some(function) = Gc::<Function>::exact(callee) else {
        return refused("call into Python: bound method of a non-function");
    };
    let given = count + 1;
    let Some((arity, fill)) = binds_positionally(function, given) else {
        return refused("call into Python: binder signature");
    };
    if function.code().is_resumable() {
        return refused("call into Python: bound generator function");
    }
    let Some(object) = heap_ref(rec, callee_slot)? else {
        return refused("call into Python: bound method object");
    };
    guard_type_is(rec, object, runtime(rec).ty(BuiltinType::Method))?;
    let func = rec.emit(IrOp::FLOAD, IrType::VAL, object.0, Field::MethodFunc as u16)?;
    // Rooted by the trace: the guard compares its bits.
    rec.kobj(callee)?;
    let bits = kval(rec, callee)?;
    rec.guard(IrOp::EQ, func, bits)?;
    let receiver = rec.emit(IrOp::FLOAD, IrType::VAL, object.0, Field::MethodSelf as u16)?;
    let mut args = Vec::with_capacity(count);
    for slot in first..first + count {
        args.push(value_ref(rec, slot)?);
    }
    rec.set(first, receiver);
    for (index, arg) in args.into_iter().enumerate() {
        rec.set(first + 1 + index, arg);
    }
    bind_defaults(rec, callee, first, given, fill)?;
    rec.push_frame(callee, first, arity)
}

/// The class and its `__init__` when `CALL A, B, C` of the class `callee` is the
/// interpreter's Python-`__init__` class plan: the call site's plan (its cached class is the
/// callee, its class version the class's, its `init` an exact non-resumable Python function
/// taking the instance and the C values positionally, trailing defaults allowed), a class whose
/// metatype is exactly `type`, of the `Instance` family, not abstract, whose `__new__` is
/// `object.__new__` (so the allocation is `instance::new`, a `NEWOBJ`).
fn class_plan(rec: &Recorder, insn: &Insn, callee: Value) -> Option<(Gc<Type>, Value)> {
    let rt = runtime(rec);
    let class = Gc::<Type>::downcast(callee)?;
    let code = rec.code();
    let site = *code.call_sites().get(insn.x as usize)?;
    let object = rt.ty(BuiltinType::Object);
    let plain = site.cached == callee
        && site.class_version != 0
        && site.class_version == class.version.get()
        && rt.type_of(callee) == rt.ty(BuiltinType::Type)
        && class.layout().kind == Some(ObjKind::Instance)
        && !class.has_flags(TypeFlags::ABSTRACT)
        && class.slot(Slot::New) == object.slot(Slot::New);
    // The site's `init` is alive only while its class version matches (sites do not trace
    // their plan's objects): read it only then.
    if !plain {
        return None;
    }
    let init = Gc::<Function>::exact(site.init).filter(|init| {
        !init.code().is_resumable() && binds_positionally(*init, insn.c + 1).is_some()
    })?;
    Some((class, init.value(rt)))
}

/// `Cls(args)` by [`class_plan`]: the callee identity, the class's own version and its
/// metatype guarded; the instance a guarded `NEWOBJ` of the class (no inline value bound:
/// `__init__`'s stores append them); the inlined `__init__` frame at B + 2 (the interpreter's
/// `enter_cont_init` placement) with the instance first, the C values after it and the
/// trailing defaults as constants under a `func.version` guard
/// ([`Recorder::push_init_frame`]: A receives the instance).
fn class_call(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    class: Gc<Type>,
    init: Value,
) -> RecResult<()> {
    let rt = runtime(rec);
    let class_value = class.value(rt);
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, class_value)?;
    let class_ref = rec.kobj(class_value)?;
    let version = rec.emit(
        IrOp::FLOAD,
        IrType::U32,
        class_ref.0,
        Field::TypeVersion as u16,
    )?;
    let expected = ir_ok(rec.ir().k32(IrType::U32, class.version.get()))?;
    rec.guard(IrOp::EQ, version, expected)?;
    guard_type_is(rec, class_ref, rt.ty(BuiltinType::Type))?;
    let given = insn.c + 1;
    let Some((arity, fill)) =
        Gc::<Function>::exact(init).and_then(|f| binds_positionally(f, given))
    else {
        return Err(Abort("class plan without a positional __init__"));
    };
    let mut args = Vec::with_capacity(insn.c);
    for slot in insn.b..insn.b + insn.c {
        args.push(value_ref(rec, slot)?);
    }
    let window = insn.b + 2;
    // Every guard before the allocation (the defaults' version guard included).
    bind_defaults(rec, init, window, given, fill)?;
    let instance = rec.emit(IrOp::NEWOBJ, IrType::OBJ.guarded(), class_ref.0, 0)?;
    rec.set(window, instance);
    for (index, arg) in args.into_iter().enumerate() {
        rec.set(window + 1 + index, arg);
    }
    rec.push_init_frame(init, window, arity, instance)
}

/// Whether `callee(receiver, ...)` is `dict.get` on an exact dict.
fn is_dict_get(rt: &Rt, callee: Value, receiver: Value) -> bool {
    receiver.is_kind(Kind::Dict)
        && matches!(
            descr::native_entry(callee),
            Some(NativeEntry::Unbound { def, owner }) if def.name == "get" && owner == rt.ty(BuiltinType::Dict)
        )
}

/// `CALL_METHOD A, B, C` of `dict.get(key[, default])` on an exact dict, when the key is
/// decided without Python: the callee identity guarded, the `dict_lookup` helper, and its
/// outcome guarded as recorded: present (the value) or absent (the default, `None` without
/// one). A key that needs Python runs the call through `CALLG`.
fn dict_get(rec: &mut Recorder, insn: &Insn, callee_slot: usize) -> RecResult<()> {
    let rt = runtime(rec);
    let (mapping, key) = (rec.value(insn.b), rec.value(insn.b + 1));
    let Some(found) = Gc::<objects::dict::Dict>::exact(mapping)
        .and_then(|mapping| dict::lookup_fast(rt, mapping, key))
    else {
        return other_call(rec, insn, rec.value(callee_slot));
    };
    let callee = rec.value(callee_slot);
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    let receiver = rec.get(insn.b)?;
    let key = value_ref(rec, insn.b + 1)?;
    let result = helpers::call(rec, helpers::DICT_LOOKUP, &[receiver, key])?;
    let missing = kval(rec, Value::MISSING)?;
    let value = if found.is_some() {
        rec.guard(IrOp::NE, result, missing)?;
        let unbound = kval(rec, Value::UNBOUND)?;
        rec.guard(IrOp::NE, result, unbound)?;
        result
    } else {
        rec.guard(IrOp::EQ, result, missing)?;
        if insn.c == 2 {
            value_ref(rec, insn.b + 2)?
        } else {
            IrRef::NONE
        }
    };
    rec.set(insn.a, value);
    Ok(())
}

/// Whether `callee(receiver, items)` is `str.join` of an exact str over an exact tuple or
/// list of at most [`helpers::JOIN_MAX`] exact strs (what the `str_join` helper joins).
fn is_str_join(rt: &Rt, callee: Value, receiver: Value, items: Value) -> bool {
    let join = matches!(
        descr::native_entry(callee),
        Some(NativeEntry::Unbound { def, owner }) if def.name == "join" && owner == rt.ty(BuiltinType::Str)
    );
    let parts =
        |values: &[Value]| values.len() <= helpers::JOIN_MAX && values.iter().all(|v| v.is_str());
    let shape = if let Some(tuple) = Gc::<Tuple>::exact(items) {
        parts(tuple::as_slice(&tuple))
    } else if let Some(items) = Gc::<list::List>::exact(items) {
        let count = list::len(items);
        count <= helpers::JOIN_MAX
            && (0..count).all(|index| list::item_at(items, index).is_some_and(|v| v.is_str()))
    } else {
        false
    };
    join && receiver.is_str() && shape
}

/// The exact Python function `__call__` of `callee`'s type when `callee` is an instance (not a
/// class, function, method or builtin) whose type has a version: what calling it runs.
fn python_call_method(rt: &Rt, callee: Value) -> Option<Value> {
    if Gc::<Type>::downcast(callee).is_some()
        || Gc::<Function>::exact(callee).is_some()
        || Gc::<BoundMethod>::downcast(callee).is_some()
        || Gc::<NativeFunction>::downcast(callee).is_some()
    {
        return None;
    }
    let ty = rt.type_of(callee);
    if ty.version.get() == 0 {
        return None;
    }
    let name = Gc::<Str>::exact(rt.name(Name::Call))?;
    let function = objects::mro::lookup_cached(rt, ty, name)?;
    Gc::<Function>::exact(function).map(|_| function)
}

/// The call of an instance whose type defines `__call__` as the exact Python function
/// `function`, with the values in `args` (`CALL`: B..B+C; `CALL_METHOD` with `NO_SELF`:
/// B+1..B+1+C): the instance's type version guarded (it fixes `__call__`), the instance bound
/// first, then `function`'s frame, in the interpreter's layout: at B with the values shifted
/// up one for `CALL`, at B (the free `NO_SELF` slot) for `CALL_METHOD`.
fn callable_instance(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    function: Value,
    args: Range<usize>,
) -> RecResult<()> {
    let Some(callable) = Gc::<Function>::exact(function) else {
        return refused("call into Python: callable object");
    };
    let given = args.len() + 1;
    let Some((arity, fill)) = binds_positionally(callable, given) else {
        return refused("call into Python: binder signature");
    };
    if callable.code().is_resumable() {
        return refused("call into Python: callable object");
    }
    let version = runtime(rec).type_of(rec.value(callee_slot)).version.get();
    let Some(object) = heap_ref(rec, callee_slot)? else {
        return refused("call into Python: callable object");
    };
    guard_type_version(rec, object, version)?;
    let window = insn.b;
    let mut values = Vec::with_capacity(args.len());
    for slot in args {
        values.push(value_ref(rec, slot)?);
    }
    rec.kobj(function)?;
    rec.set(window, object);
    for (index, value) in values.into_iter().enumerate() {
        rec.set(window + 1 + index, value);
    }
    bind_defaults(rec, function, window, given, fill)?;
    rec.push_frame(function, window, arity)
}

/// The builtin types whose construction from builtin containers runs no Python: their
/// `__name__`s (builtin types are immutable, and a non-heap type of that name is the one).
const CONTAINER_CONSTRUCTORS: [&str; 5] = ["enumerate", "zip", "reversed", "list", "tuple"];

/// The builtin types whose construction from one exact int (immediate or big), float or str
/// runs no Python (`str(3)`, `int("7")`, `float(2**70)`): their `__name__`s.
const SCALAR_CONSTRUCTORS: [&str; 3] = ["str", "int", "float"];

/// The argument slots of `insn` when it is a plain `CALL` (or `CALL_METHOD` with `NO_SELF`)
/// of one of [`CONTAINER_CONSTRUCTORS`] with one or two exact list, tuple, str or dict
/// arguments (`zip` two at most, the others one), or of one of [`SCALAR_CONSTRUCTORS`] with
/// one exact int, float or str.
fn container_constructor(rec: &Recorder, insn: &Insn, callee: Value) -> Option<Range<usize>> {
    let class =
        Gc::<Type>::downcast(callee).filter(|class| !class.has_flags(TypeFlags::HEAP_TYPE))?;
    let name = Gc::<Str>::exact(class.name.get())?;
    let zip = text_is(name, "zip");
    let scalar = SCALAR_CONSTRUCTORS
        .iter()
        .any(|&known| text_is(name, known));
    if !scalar {
        CONTAINER_CONSTRUCTORS
            .iter()
            .find(|&&known| text_is(name, known))?;
    }
    let first = match insn.op {
        Op::CALL => insn.b,
        Op::CALL_METHOD if rec.value(insn.b).is_no_self() => insn.b + 1,
        _ => return None,
    };
    let args = first..first + insn.c;
    let shape = if zip {
        (1..=2).contains(&insn.c)
    } else {
        insn.c == 1
    };
    let containers = args.clone().all(|slot| {
        let kind = rec.value(slot).kind();
        if scalar {
            matches!(kind, Kind::Int | Kind::BigInt | Kind::Float | Kind::Str)
        } else {
            matches!(kind, Kind::List | Kind::Tuple | Kind::Str | Kind::Dict)
        }
    });
    (shape && containers).then_some(args)
}

/// A [`container_constructor`] call: the callee's identity and each argument's kind guarded
/// (the kind tag of a typed read fixes an exact builtin container, whose iteration runs no
/// Python), then the `new_builtin` helper (`ERRCHK`), its result to A.
fn new_builtin(
    rec: &mut Recorder,
    insn: &Insn,
    callee: Value,
    args: Range<usize>,
) -> RecResult<()> {
    let callee_slot = insn
        .b
        .checked_sub(2)
        .ok_or(Abort("malformed call window"))?;
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    let count = args.len();
    let mut refs = [IrRef::NONE; 2];
    for (index, slot) in args.enumerate() {
        refs[index] = rec.get(slot)?;
    }
    let ty = rec.kobj(callee)?;
    let nargs = ir_ok(rec.ir().ki64(i64::try_from(count).unwrap_or(0)))?;
    let result = helpers::call(rec, helpers::NEW_BUILTIN, &[ty, nargs, refs[0], refs[1]])?;
    rec.set(insn.a, result);
    Ok(())
}

/// A call of a callee that is neither inlined nor a leaf: a builtin function, method
/// descriptor or builtin type (`enumerate`, `zip`, `list`…, whose construction runs no
/// Python frame of its own) runs through `CALLG` (the interpreter's own path, the frame
/// written back, as introspecting builtins such as `locals()` need); anything else (a class
/// defined in Python, a bound method, a callable instance, all of which may run Python
/// frames) is a refused Python call. A native consumer (`''.join(<genexpr>)`, `sum`,
/// `sorted(xs, key=f)`) is a `CALLG` too: while recording, the generator or function runs as
/// nested frames under the recording dispatch, bounded by [`super::NESTED_MAX`]; the
/// compiled step runs it at full speed (a fed generator's loop trace included).
fn other_call(rec: &mut Recorder, insn: &Insn, callee: Value) -> RecResult<()> {
    if let Some(args) = container_constructor(rec, insn, callee) {
        return new_builtin(rec, insn, callee, args);
    }
    // An exception class, builtin or defined in Python (no Python step in its construction).
    if let Some(class) = native_construction(rec, insn, callee) {
        return construct_natively(rec, insn, class);
    }
    let builtin_type =
        Gc::<Type>::downcast(callee).is_some_and(|class| !class.has_flags(TypeFlags::HEAP_TYPE));
    if Gc::<NativeFunction>::downcast(callee).is_some() || builtin_type {
        return generic::callg(rec, insn);
    }
    refused("call into Python: callable object")
}

/// The class `callee` when `CALL` constructs it without running Python: a builtin exception
/// class or one defined in Python, whose metaclass is exactly `type` (`BaseException` and its
/// subclasses store their arguments and call nothing), with a version, whose `__new__` and
/// `__init__` both resolve to native callables, called with at most two arguments none of
/// which is a generator or Python callable.
fn native_construction(rec: &Recorder, insn: &Insn, callee: Value) -> Option<Gc<Type>> {
    let rt = runtime(rec);
    let class = Gc::<Type>::downcast(callee)?;
    let native = |slot: Slot| {
        class
            .slot(slot)
            .is_none_or(|value| Gc::<NativeFunction>::downcast(value).is_some())
    };
    let plain = insn.op == Op::CALL
        && insn.c <= 2
        && rt.type_of(callee) == rt.ty(BuiltinType::Type)
        && class.version.get() != 0
        && mro::is_subtype(class, rt.ty(BuiltinType::BaseException))
        && native(Slot::New)
        && native(Slot::Init)
        && !runs_python_through(rec, insn);
    plain.then_some(class)
}

/// A [`native_construction`] call: the callee's identity and the class's own version guarded
/// (which fixes its `__new__` and `__init__`), then the `new_builtin` helper (`ERRCHK`) on
/// the arguments as they are, the instance to A.
fn construct_natively(rec: &mut Recorder, insn: &Insn, class: Gc<Type>) -> RecResult<()> {
    let rt = runtime(rec);
    let class_value = class.value(rt);
    let callee_slot = insn
        .b
        .checked_sub(2)
        .ok_or(Abort("malformed call window"))?;
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, class_value)?;
    let class_ref = rec.kobj(class_value)?;
    let version = rec.emit(
        IrOp::FLOAD,
        IrType::U32,
        class_ref.0,
        Field::TypeVersion as u16,
    )?;
    let expected = ir_ok(rec.ir().k32(IrType::U32, class.version.get()))?;
    rec.guard(IrOp::EQ, version, expected)?;
    let none = kval(rec, Value::NONE)?;
    let mut refs = [none; 2];
    for (index, slot) in (insn.b..insn.b + insn.c).enumerate() {
        refs[index] = value_ref(rec, slot)?;
        refs[index] = rec.boxed(refs[index])?;
    }
    let nargs = ki64(rec, i64::try_from(insn.c).unwrap_or(0))?;
    if objects::typeops::direct_construct(runtime(rec), class).is_some() {
        // The direct constructor (an exception: the instance with its `args` tuple), no
        // generic call.
        let result = helpers::call(
            rec,
            helpers::NEW_DIRECT,
            &[class_ref, nargs, refs[0], refs[1]],
        )?;
        let unbound = kval(rec, Value::UNBOUND)?;
        rec.guard(IrOp::NE, result, unbound)?;
        rec.set(insn.a, result);
        return Ok(());
    }
    let result = helpers::call(
        rec,
        helpers::NEW_BUILTIN,
        &[class_ref, nargs, refs[0], refs[1]],
    )?;
    rec.set(insn.a, result);
    Ok(())
}

/// Whether an argument of the call `insn` (the receiver too, for `CALL_METHOD`) is a
/// generator or a Python function or bound method: a native callee that iterates or calls
/// it runs Python frames.
fn runs_python_through(rec: &Recorder, insn: &Insn) -> bool {
    let window = match insn.op {
        Op::CALL_METHOD => insn.b..insn.b + 1 + insn.c,
        _ => insn.b..insn.b + insn.c,
    };
    window.into_iter().any(|slot| {
        let value = rec.value(slot);
        AnyGen::downcast(value).is_some()
            || Gc::<Function>::exact(value).is_some()
            || Gc::<BoundMethod>::downcast(value).is_some()
    })
}

/// A Python call the recorder does not inline, for the reason `why` (an abort reason that
/// starts with `call into Python`): a trace never runs it as a nested interpreter activation,
/// so the recording stops there; stitching ends the trace at the call instead (jit.md
/// §"Stitching").
///
/// # Errors
/// Always: `why`.
const fn refused(why: &'static str) -> RecResult<()> {
    Err(Abort(why))
}

/// A call of `callee` (in slot `callee_slot`) with the arguments in slots `args`: a leaf
/// when it is one for these arguments, an instance's Python `__call__` inlined, else
/// [`other_call`].
fn call_leaf(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    args: Range<usize>,
) -> RecResult<()> {
    let rt = runtime(rec);
    let values: [Value; 3] = core::array::from_fn(|index| {
        args.clone()
            .nth(index)
            .map_or(Value::UNBOUND, |slot| rec.value(slot))
    });
    let count = args.len();
    let leaf = leaf_of(rt, rec.value(callee_slot))
        .filter(|&leaf| accepts(rt, leaf, &values[..count.min(3)], count));
    let Some(leaf) = leaf else {
        let callee = rec.value(callee_slot);
        if let Some(function) = python_call_method(rt, callee) {
            return callable_instance(rec, insn, callee_slot, function, args);
        }
        return other_call(rec, insn, callee);
    };
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, rec.value(callee_slot))?;
    let result = emit_leaf(rec, leaf, args, &values[..count.min(3)])?;
    rec.set(insn.a, result);
    Ok(())
}

/// Whether `text` is exactly the ASCII string `expected`.
fn text_is(text: Gc<Str>, expected: &str) -> bool {
    string::len(text) == expected.len()
        && string::code_points(text)
            .zip(expected.bytes())
            .all(|(point, byte)| point == u32::from(byte))
}

/// The module `__name__` and the name of `callee` when it is a function of a native module.
fn module_function(rt: &Rt, callee: Value) -> Option<(Gc<Str>, &'static str)> {
    let Some(NativeEntry::Bound { def, bound }) = descr::native_entry(callee) else {
        return None;
    };
    let module = Gc::<Module>::downcast(bound)?;
    let key = Gc::<Str>::exact(rt.name(Name::DunderName))?;
    let name = Gc::<Str>::exact(dict::get_str(module::namespace(module), key)?)?;
    Some((name, def.name))
}

/// `CALL A, B, 1` of the builtin `next` on an exact list, tuple or small range iterator that
/// is exhausted (and so raises `StopIteration()`): the callee's identity, the iterator's
/// exhaustion guards and release (as its step performs them), then the call itself through
/// `raised_by`, which hands back the exception the builtin raised (`UNBOUND`, an exit, if it
/// did not). `Ok(None)` for any other call.
pub(super) fn next_raising(rec: &mut Recorder, insn: &Insn) -> RecResult<Option<IrRef>> {
    let Some(callee_slot) = insn.b.checked_sub(2) else {
        return Ok(None);
    };
    let rt = runtime(rec);
    let callee = rec.value(callee_slot);
    let is_next = module_function(rt, callee)
        .is_some_and(|(module, name)| name == "next" && text_is(module, "builtins"));
    // The iterator as it was before the call ran (the call released it).
    let end = rec.call_arg_end();
    let (true, Op::CALL, 1, Some(end)) = (is_next, insn.op, insn.c, end) else {
        return Ok(None);
    };
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    let Some(it) = heap_ref(rec, insn.b)? else {
        return Ok(None);
    };
    iter::end_guard(rec, it, end)?;
    access::raised_by(rec, access::RAISED_BY_CALL, callee_ref, it).map(Some)
}

/// True when `callee` is the function `name` of the `builtins` module.
fn is_builtin(rt: &Rt, callee: Value, name: &str) -> bool {
    module_function(rt, callee)
        .is_some_and(|(module, function)| function == name && text_is(module, "builtins"))
}

/// The leaf `callee` is: the `range` class, or a `builtins` or `math` function by name.
fn leaf_of(rt: &Rt, callee: Value) -> Option<Leaf> {
    if Gc::<Type>::downcast(callee) == Some(rt.ty(BuiltinType::Range)) {
        return Some(Leaf::Range);
    }
    let (name, def_name) = module_function(rt, callee)?;
    if text_is(name, "builtins") {
        match def_name {
            "len" => Some(Leaf::Len),
            "abs" => Some(Leaf::Abs),
            "min" => Some(Leaf::Min),
            "max" => Some(Leaf::Max),
            "isinstance" => Some(Leaf::IsInstance),
            "ord" => Some(Leaf::Ord),
            "iter" => Some(Leaf::Iter),
            _ => None,
        }
    } else if text_is(name, "math") {
        match def_name {
            "sqrt" => Some(Leaf::Sqrt),
            "sin" => Some(Leaf::Sin),
            "cos" => Some(Leaf::Cos),
            "floor" => Some(Leaf::Floor),
            _ => None,
        }
    } else {
        None
    }
}

/// True for an int (not a bool) or a float.
const fn is_number(value: Value) -> bool {
    value.is_kind(Kind::Int) || value.is_kind(Kind::Float)
}

/// Whether `leaf` called with the `count` arguments `args` (the first three) is computed by
/// the IR with the builtin's exact result (no exception, no other path).
fn accepts(rt: &Rt, leaf: Leaf, args: &[Value], count: usize) -> bool {
    match (leaf, args) {
        (Leaf::Len, [x]) => matches!(x.kind(), Kind::List | Kind::Tuple | Kind::Dict | Kind::Str),
        (Leaf::Iter, [x]) => {
            matches!(x.kind(), Kind::List | Kind::Tuple | Kind::Str | Kind::Dict)
                || rt.is_exact(*x, BuiltinType::Range)
        }
        (Leaf::Ord, [x]) => Gc::<Str>::exact(*x)
            .and_then(string::single_code_point)
            .is_some(),
        (Leaf::Abs | Leaf::Floor, [x]) => is_number(*x),
        (Leaf::Min | Leaf::Max, [a, b]) => is_number(*a) && is_number(*b) && a.kind() == b.kind(),
        (Leaf::Sqrt, [x]) => {
            (x.is_kind(Kind::Float) && x.as_f64() >= 0.0)
                || (x.is_kind(Kind::Int) && x.as_int() >= 0)
        }
        (Leaf::Sin | Leaf::Cos, [x]) => {
            x.is_kind(Kind::Int) || (x.is_kind(Kind::Float) && x.as_f64().is_finite())
        }
        (Leaf::IsInstance, [x, class_value]) => {
            let ty = rt.type_of(*x);
            isinstance_classes(rt, *class_value).is_some()
                && (x.kind() != Kind::Obj || ty.version.get() != 0)
                && x.kind() != Kind::Special
        }
        (Leaf::Range, _) => {
            (1..=3).contains(&count) && args.iter().all(|arg| arg.is_kind(Kind::Int))
        }
        _ => false,
    }
}

/// Guards that the ref `r` is the object `value` (rooted by the trace).
pub(super) fn guard_identity(rec: &mut Recorder, r: IrRef, value: Value) -> RecResult<()> {
    let constant = rec.kobj(value)?;
    let expected = if rec.ir().ty(r).base() == IrType::VAL {
        kval(rec, value)?
    } else {
        constant
    };
    if rec.ir().ty(r).base() != rec.ir().ty(expected).base() {
        return Err(Abort("callee of an unexpected type"));
    }
    rec.guard(IrOp::EQ, r, expected)
}

/// The `flt` of the number ref `x` (an `int` converts exactly).
fn as_float(rec: &mut Recorder, x: IrRef) -> RecResult<IrRef> {
    if rec.ir().ty(x).base() == IrType::FLT {
        return Ok(x);
    }
    rec.emit(
        IrOp::CONV,
        IrType::FLT,
        x.0,
        conv_mode(IrType::INT, IrType::FLT),
    )
}

/// A `flt` constant.
fn kflt(rec: &mut Recorder, value: f64) -> RecResult<IrRef> {
    ir_ok(rec.ir().kflt(value))
}

/// Emits `leaf` on the argument slots `args` (runtime values `values`, accepted by
/// [`accepts`]); the result's ref.
fn emit_leaf(
    rec: &mut Recorder,
    leaf: Leaf,
    args: Range<usize>,
    values: &[Value],
) -> RecResult<IrRef> {
    let first = args.start;
    match leaf {
        Leaf::Len => {
            let x = rec.get(first)?;
            let int_mode = conv_mode(IrType::I64, IrType::INT);
            if rec.ir().ty(x).base() == IrType::STR {
                let len = helpers::call(rec, helpers::STR_LEN, &[x])?;
                return rec.emit(IrOp::CONV, IrType::INT.guarded(), len.0, int_mode);
            }
            let field = match rec.ir().ty(x).base() {
                IrType::LIST => Field::ListLen,
                IrType::TUPLE => Field::TupleLen,
                _ => Field::DictUsed,
            };
            let len = rec.emit(IrOp::FLOAD, IrType::I64, x.0, field as u16)?;
            rec.emit(
                IrOp::CONV,
                IrType::INT.guarded(),
                len.0,
                conv_mode(IrType::I64, IrType::INT),
            )
        }
        Leaf::Iter => {
            // The container's kind (or `range`'s exact type) guarded, then `new_iter`.
            let source = values[0];
            let x = if source.kind() == Kind::Obj {
                let object = heap_ref(rec, first)?.ok_or(Abort("iter of an immediate"))?;
                guard_type_is(rec, object, runtime(rec).type_of(source))?;
                object
            } else {
                rec.get(first)?
            };
            iter::new_iter(rec, x)
        }
        Leaf::Ord => {
            let x = rec.get(first)?;
            let point = helpers::call(rec, helpers::ORD, &[x])?;
            let missing = kval(rec, Value::MISSING)?;
            rec.guard(IrOp::NE, point, missing)?;
            Ok(point)
        }
        Leaf::Abs => {
            let x = rec.get(first)?;
            if rec.ir().ty(x).base() == IrType::INT {
                rec.emit(IrOp::ABS, IrType::INT.guarded(), x.0, 0)
            } else {
                rec.emit(IrOp::ABS, IrType::FLT, x.0, 0)
            }
        }
        Leaf::Min | Leaf::Max => {
            let a = rec.get(first)?;
            let b = rec.get(first + 1)?;
            let t = rec.ir().ty(a).base();
            if rec.ir().ty(b).base() != t {
                return Err(Abort("min/max operands of different kinds"));
            }
            let op = if leaf == Leaf::Min {
                IrOp::MIN
            } else {
                IrOp::MAX
            };
            rec.emit(op, t, a.0, b.0)
        }
        Leaf::IsInstance => {
            let x = rec.get(first)?;
            let rt = runtime(rec);
            let class_value = values[1];
            let classes = isinstance_classes(rt, class_value).ok_or(Abort("isinstance classes"))?;
            let class_ref = value_ref(rec, first + 1)?;
            if Gc::<Type>::downcast(class_value).is_some() {
                guard_identity(rec, class_ref, class_value)?;
            } else {
                // A tuple of classes (often built afresh from globals): its length and each
                // item's identity.
                let tuple = rec.get(first + 1)?;
                let len = rec.emit(IrOp::FLOAD, IrType::I64, tuple.0, Field::TupleLen as u16)?;
                let expected = ki64(rec, i64::try_from(classes.len()).unwrap_or(0))?;
                rec.guard(IrOp::EQ, len, expected)?;
                let items = rec.emit(IrOp::FREF, IrType::PTR, tuple.0, Field::TupleItem0 as u16)?;
                for (index, &class) in classes.iter().enumerate() {
                    let offset = ki64(rec, i64::try_from(index).unwrap_or(0))?;
                    let at = aref(rec, items, offset)?;
                    let item = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
                    guard_identity(rec, item, class.value(rt))?;
                }
            }
            let x_type = rec.ir().ty(x).base();
            if x_type == IrType::OBJ {
                let version = rt.type_of(values[0]).version.get();
                guard_type_version(rec, x, version)?;
            } else if x_type == IrType::VAL {
                return Err(Abort("isinstance of an untyped value"));
            }
            // The exact type is fixed now (its kind, or its version), and with it the MRO.
            let ty = rt.type_of(values[0]);
            let holds = classes.iter().any(|&class| mro::is_subtype(ty, class));
            Ok(if holds { IrRef::TRUE } else { IrRef::FALSE })
        }
        Leaf::Sqrt => {
            let x = rec.get(first)?;
            let x = as_float(rec, x)?;
            let zero = kflt(rec, 0.0)?;
            rec.guard(IrOp::GE, x, zero)?;
            rec.emit(IrOp::FPMATH, IrType::FLT, x.0, FPM_SQRT)
        }
        Leaf::Sin | Leaf::Cos => {
            let x = rec.get(first)?;
            let x = as_float(rec, x)?;
            let magnitude = rec.emit(IrOp::ABS, IrType::FLT, x.0, 0)?;
            let infinity = kflt(rec, f64::INFINITY)?;
            rec.guard(IrOp::LT, magnitude, infinity)?;
            let id = if leaf == Leaf::Sin {
                helpers::SIN
            } else {
                helpers::COS
            };
            helpers::call(rec, id, &[x])
        }
        Leaf::Floor => {
            let x = rec.get(first)?;
            if rec.ir().ty(x).base() == IrType::INT {
                return Ok(x);
            }
            let floor = rec.emit(IrOp::FPMATH, IrType::FLT, x.0, FPM_FLOOR)?;
            rec.emit(
                IrOp::CONV,
                IrType::INT.guarded(),
                floor.0,
                conv_mode(IrType::FLT, IrType::INT),
            )
        }
        Leaf::Range => {
            let mut parts = [IrRef::NONE_OPERAND; 3];
            for (part, slot) in parts.iter_mut().zip(args.clone()) {
                *part = rec.get(slot)?;
            }
            let zero = ir_ok(rec.ir().kint(0))?;
            let one = ir_ok(rec.ir().kint(1))?;
            let [start, stop, step] = match args.len() {
                1 => [zero, parts[0], one],
                2 => [parts[0], parts[1], one],
                _ => parts,
            };
            helpers::call(rec, helpers::RANGE_NEW, &[start, stop, step])
        }
    }
}

// ── operators defined in Python ─────────────────────────────────────────────────────────

/// An operand of an operator: its value at recording and its ref.
#[derive(Clone, Copy, Debug)]
pub(super) struct OperandRef {
    /// The value at recording.
    pub(super) value: Value,
    /// Its ref (typed or `val`).
    pub(super) r: IrRef,
}

/// `a <operator> b` (`insn` a binary, in-place or value-producing comparison instruction)
/// when the interpreter's first protocol step is a plain Python special method
/// (`vm::dunder::operator_step`, so the method, its arguments and the continuation flags are
/// exactly the interpreter's): each instance operand's type version guarded (a builtin kind's
/// tag already fixes its type), then the method inlined in the interpreter's
/// `CONT_OPERATOR` frame (`AboveResult::Operator`: its `RETURN` guards a result other than
/// `NotImplemented` and writes A). `Ok(false)` when the step is not a Python method: the
/// caller records the instruction as before.
pub(super) fn binary_dunder(
    rec: &mut Recorder,
    insn: &Insn,
    a: OperandRef,
    b: OperandRef,
    operator: vm::dunder::Operator,
) -> RecResult<bool> {
    let rt = runtime(rec);
    let Some(step) = vm::dunder::operator_step(rt, operator, a.value, b.value) else {
        return Ok(false);
    };
    let a_ref = operand_guard(rec, a)?;
    let b_ref = operand_guard(rec, b)?;
    // The step's arguments are the operands, possibly swapped (a reflected method).
    let (receiver, other) = if step.receiver == a.value && step.other == b.value {
        (a_ref, b_ref)
    } else if step.receiver == b.value && step.other == a.value {
        (b_ref, a_ref)
    } else {
        return Err(Abort("call into Python: operator arguments"));
    };
    let method = step.method.value(rt);
    let after = AboveResult::Operator {
        dst: insn.a,
        flags: step.flags,
        a: a_ref,
        b: b_ref,
    };
    rec.push_above_frame(method, &[receiver, other], after)?;
    Ok(true)
}

/// The ref of operand `operand` with its type fixed: an instance (`obj`) unboxed if needed
/// and its type version guarded; any other kind keeps its ref (its kind's tag, guarded when
/// the ref was typed, fixes an exact builtin type).
fn operand_guard(rec: &mut Recorder, operand: OperandRef) -> RecResult<IrRef> {
    if operand.value.kind() != Kind::Obj {
        return Ok(operand.r);
    }
    let r = if rec.ir().ty(operand.r).base() == IrType::VAL {
        rec.emit(IrOp::UNBOX, IrType::OBJ.guarded(), operand.r.0, 0)?
    } else {
        operand.r
    };
    let version = runtime(rec).type_of(operand.value).version.get();
    if version == 0 {
        return Err(Abort("call into Python: operator on an unversioned type"));
    }
    guard_type_version(rec, r, version)?;
    Ok(r)
}
