//! Counter idioms fused into one step that adds one to an int count or starts it at 1, for
//! hit and miss alike, so a loop over mixed keys runs without exits. On a JS `Map` the step is
//! `JsLeaf::MapIncrement` on its table:
//!
//! - `map.set(key, (map.get(key) ?? 0) + 1)`: `CALL_METHOD get`, `JS_BR_CMP r, null, ==`
//!   jumping when it fails, `LOAD_SMALLINT r, 0`, then `JS_BINOP_K sum, r, 1 +` and
//!   `CALL_METHOD set` of the same map, key and sum;
//! - `map.set(key, (map.get(key) || 0) + 1)`: the same with `JS_BR_TRUTHY r` jumping when
//!   truthy;
//! - `map.set(key, map.has(key) ? map.get(key) + 1 : 1)`: `CALL_METHOD has`, `JS_BR_TRUTHY`
//!   jumping when falsy to `LOAD_SMALLINT sum, 1`, else `JS_LOAD_METHOD get` of the map,
//!   `MOVE` of the key, `CALL_METHOD get`, `JS_BINOP_K sum, r, 1 +` and `JMP` to the set.
//!
//! On an exact JS object (a plain one or a `JsProtoDict`, a null-prototype one included) with
//! a string key, `o[k] = (o[k] || 0) + 1` and `?? 0` (`JS_GET_ELEM`, the same test and
//! `LOAD_SMALLINT`, the add, `JS_SET_ELEM` of the same object and key) is
//! `js_runtime::data_increment`, which also proves that a missing key is missing from every
//! prototype, so the read gives `undefined`.
//!
//! While the keys at a Map site hit, the step is inline instead: the table probe, the entry's
//! int plus one (overflow guarded) stored back, under a speculated guard on the hit; when misses
//! make that guard hot the site is refused and recorded again with the native step, which
//! handles hit and miss alike.
//!
//! A step declines (`UNBOUND`, nothing changed) for a present value that is not an int, a count
//! past the int range or a receiver or key it does not handle, and the trace exits before the
//! first instruction, which the interpreter runs again. The recorder records the first
//! instruction as the step and skips the rest while the interpreter runs them ([`Skip`]).

use abi::{Op, Value};
use compiler::opflags::{JS_BR_CMP_AEQ, JS_BR_CMP_MAX, JS_BR_IF_FALSE, JS_BR_IF_TRUE, JS_OP_ADD};
use objects::descr::{self, NativeEntry};
use objects::string::Str;
use objects::Gc;
use vm::js_runtime::JsLeaf;

use super::diamond::Skip;
use super::{binop_op, flags};
use crate::helpers::{self, natives};
use crate::ir::{IrOp, IrType};
use crate::record::{Insn, RecResult, Recorder, access, calls, decode};

/// The instructions after the first call that the step stands for.
struct Shape {
    /// The `CALL_METHOD set` that ends the idiom.
    set: Insn,
    /// The register of the sum (`set`'s value argument).
    sum: usize,
    /// For `has`: the `JS_LOAD_METHOD get`, the `MOVE` of its key argument and the name `get`.
    get: Option<(Insn, Insn, Gc<Str>)>,
    /// For `has`: the registers the idiom writes with a value that depends on the path taken,
    /// which must be dead after it.
    scratch: [usize; 6],
}

/// Whether `insn` is `JS_BINOP_K sum, value, 1` adding.
fn adds_one(rec: &Recorder, insn: &Insn, value: usize) -> bool {
    insn.op == Op::JS_BINOP_K
        && insn.b == value
        && binop_op(insn) == JS_OP_ADD
        && rec.code().consts().get(insn.c).copied() == Value::int(1)
}

/// The `JS_BINOP_K sum, r, 1 +` after the read `first` into `r` that `?? 0` or `|| 0`
/// replaces by 0 when nullish or falsy: `JS_BR_CMP r, null, ==` jumping when it fails, or
/// `JS_BR_TRUTHY r` jumping when truthy, over `LOAD_SMALLINT r, 0`.
fn zero_default_add(rec: &Recorder, first: &Insn) -> Option<Insn> {
    let code = rec.code();
    let result = first.a;
    let test = decode(code, first.next)?;
    let nullish = test.op == Op::JS_BR_CMP
        && test.a == result
        && flags(test.c) & abi::JS_BR_CMP_CONST != 0
        && flags(test.c) & JS_BR_CMP_MAX == JS_BR_CMP_AEQ << 1
        && code.consts().get(test.b).copied() == Some(Value::NONE);
    let falsy = test.op == Op::JS_BR_TRUTHY && test.a == result && flags(test.b) == JS_BR_IF_TRUE;
    if !(nullish || falsy) {
        return None;
    }
    let zero = decode(code, test.next)?;
    if zero.op != Op::LOAD_SMALLINT || zero.a != result || zero.sd != 0 || zero.next != test.target() {
        return None;
    }
    let add = decode(code, zero.next)?;
    adds_one(rec, &add, result).then_some(add)
}

/// The idiom after the call `first` (`get` or `has`, the `JsLeaf` `leaf`), from the code alone.
fn shape(rec: &Recorder, first: &Insn, leaf: JsLeaf) -> Option<Shape> {
    let code = rec.code();
    let result = first.a;
    match leaf {
        JsLeaf::MapGet => {
            let add = zero_default_add(rec, first)?;
            let set = decode(code, add.next)?;
            Some(Shape { set, sum: add.a, get: None, scratch: [result; 6] })
        }
        JsLeaf::MapHas => {
            let test = decode(code, first.next)?;
            if test.op != Op::JS_BR_TRUTHY || test.a != result || flags(test.b) != JS_BR_IF_FALSE {
                return None;
            }
            let load = decode(code, test.next)?;
            let key = decode(code, load.next)?;
            let call = decode(code, key.next)?;
            if load.op != Op::JS_LOAD_METHOD
                || key.op != Op::MOVE
                || call.op != Op::CALL_METHOD
                || call.c != 1
                || call.b != load.a + 2
                || key.a != call.b + 1
            {
                return None;
            }
            let name = code.attr_sites().get(load.c).and_then(|site| Gc::<Str>::exact(site.name))?;
            if objects::string::narrow_units(&name) != Some(b"get".as_slice()) {
                return None;
            }
            let add = decode(code, call.next)?;
            let jump = decode(code, add.next)?;
            let one = decode(code, jump.next)?;
            if !adds_one(rec, &add, call.a)
                || jump.op != Op::JMP
                || one.pc != test.target()
                || one.op != Op::LOAD_SMALLINT
                || one.a != add.a
                || one.sd != 1
                || one.next != jump.target()
            {
                return None;
            }
            let set = decode(code, one.next)?;
            Some(Shape {
                set,
                sum: add.a,
                get: Some((load, key, name)),
                scratch: [result, load.a, load.a + 1, load.a + 2, key.a, call.a],
            })
        }
        _ => None,
    }
}

/// Whether registers `a` and `b` hold one value: the same register, or the same ref (the
/// loads of one local).
fn same(rec: &mut Recorder, a: usize, b: usize) -> RecResult<bool> {
    Ok(a == b || rec.get(a)? == rec.get(b)?)
}

/// The builtin of the collection leaf `leaf` that `value` is, with its definition.
fn builtin(value: Value, leaf: JsLeaf) -> Option<&'static objects::MethodDef> {
    if JsLeaf::of(value) != Some(leaf) {
        return None;
    }
    match descr::native_entry(value)? {
        NativeEntry::Bound { def, .. } | NativeEntry::Unbound { def, .. } => Some(def),
    }
}

/// Records the counter idiom that starts with the call `first` of the Map builtin `leaf`
/// (`get` or `has`, its callee guarded) on the exact `Map` `receiver` in `slot`, with the key
/// in `key`: one `JsLeaf::MapIncrement` step for the whole idiom. `false` with nothing
/// emitted when the code or the values are not that idiom.
pub(in crate::record) fn map_counter(
    rec: &mut Recorder,
    first: &Insn,
    leaf: JsLeaf,
    (slot, receiver): (usize, Value),
    key: usize,
) -> RecResult<bool> {
    if rec.js_skip.is_some() || rec.elided.is_some() || rec.snap_override.is_some() {
        return Ok(false);
    }
    let Some(shape) = shape(rec, first, leaf) else {
        return Ok(false);
    };
    let set = shape.set;
    let Some(set_callee) = set.b.checked_sub(2) else {
        return Ok(false);
    };
    let set_value = rec.value(set_callee);
    let Some(set_def) = builtin(set_value, JsLeaf::MapSet) else {
        return Ok(false);
    };
    // The set and the `has` variant's get must name the same map and key.
    if set.op != Op::CALL_METHOD
        || set.c != 2
        || set.b + 2 != shape.sum
        || !same(rec, set.b, slot)?
        || !same(rec, set.b + 1, key)?
    {
        return Ok(false);
    }
    if let Some((load, key_move, _)) = shape.get
        && (!same(rec, load.b, slot)? || !same(rec, key_move.d as usize, key)?)
    {
        return Ok(false);
    }
    let end = set.next;
    // The `has` variant's registers hold path-dependent values after it: they must be dead.
    let first_result = shape.get.is_none().then_some(first.a);
    if first_result.is_none() {
        let Some(row) = rec.live.index_of(end) else {
            return Ok(false);
        };
        if shape.scratch.iter().any(|&reg| rec.live.contains(row, reg as u32)) {
            return Ok(false);
        }
    }
    let rt = access::runtime(rec);
    if !JsLeaf::MapIncrement.accepts(rt, receiver, rec.value(key), Value::UNDEFINED)
        || !access::js_table_fits(rec, JsLeaf::MapIncrement, receiver)
    {
        return Ok(false);
    }
    // The `has` variant looks `get` up on the map after `has`: an own property or a changed
    // class would find another one. The class version pins its namespace's `get`.
    if let Some((_, _, name)) = shape.get {
        let class = rt.type_of(receiver);
        let found = objects::mro::lookup_cached(rt, class, name);
        if class.version.get() == 0 || found.and_then(|value| builtin(value, JsLeaf::MapGet)).is_none() {
            return Ok(false);
        }
        let object = rec.get(slot)?;
        access::guard_type_version(rec, object, class.version.get())?;
        if !access::guard_pristine_native(rec, slot, receiver)? {
            return Ok(false);
        }
    }
    calls::guard_target(rec, set_callee, set_value, set_def)?;
    // While hits at this site stay hits, the step is inline: probe, add, store. Once misses
    // there turn hot ([`crate::record::divisor::refuse`]), one native step for both.
    let site = rec.code().at(first.pc).addr();
    let inline = if crate::record::divisor::allowed(site) {
        access::js_collection_probe(rec, JsLeaf::MapIncrement, (Some(slot), receiver), Some(key), None)?
    } else {
        None
    };
    let count = match inline {
        Some(count) => count,
        None => {
            let table = access::js_table(rec, JsLeaf::MapIncrement, (Some(slot), receiver))?;
            let key_ref = access::value_ref(rec, key)?;
            let selector = rec.ki64(JsLeaf::MapIncrement as i64)?;
            let unused = rec.kval(Value::UNDEFINED)?;
            let count = helpers::call(rec, natives::JS_TABLE_INCREMENT, &[selector, table, key_ref, unused])?;
            // Only ints come back; `UNBOUND` (declined, nothing changed) fails the unbox.
            rec.emit(IrOp::UNBOX, IrType::INT.guarded(), count.0, 0)?
        }
    };
    if let Some(result) = first_result {
        // The read, or 0 for a missing (or falsy zero) one: the count less one.
        let one = rec.kint(1)?;
        let before = rec.emit(IrOp::SUB, IrType::INT, count.0, one.0)?;
        rec.set(result, before);
    }
    rec.set(shape.sum, count);
    let map = rec.get(slot)?;
    rec.set(set.a, map);
    rec.js_skip = Some(Skip::Join(end));
    Ok(true)
}

/// Records `o[k] = (o[k] || 0) + 1` or `?? 0` that starts with the read `get`
/// (`JS_GET_ELEM`) as one `js_object_increment` step when `js_runtime::data_increment` takes
/// the recorded object and key. `false` with nothing emitted otherwise.
pub(in crate::record) fn object_counter(rec: &mut Recorder, get: &Insn) -> RecResult<bool> {
    if rec.js_skip.is_some() || rec.elided.is_some() || rec.snap_override.is_some() {
        return Ok(false);
    }
    let Some(add) = zero_default_add(rec, get) else {
        return Ok(false);
    };
    let Some(store) = decode(rec.code(), add.next) else {
        return Ok(false);
    };
    if store.op != Op::JS_SET_ELEM
        || store.a != add.a
        || !same(rec, store.b, get.b)?
        || !same(rec, store.c, get.c)?
    {
        return Ok(false);
    }
    let (object, key) = (rec.value(get.b), rec.value(get.c));
    if !vm::js_runtime::data_increment_accepts(access::runtime_mut(rec), object, key) {
        return Ok(false);
    }
    let object = access::value_ref(rec, get.b)?;
    let key = access::value_ref(rec, get.c)?;
    let count = helpers::call(rec, natives::JS_OBJECT_INCREMENT, &[object, key])?;
    let count = rec.emit(IrOp::UNBOX, IrType::INT.guarded(), count.0, 0)?;
    let one = rec.kint(1)?;
    let before = rec.emit(IrOp::SUB, IrType::INT, count.0, one.0)?;
    rec.set(get.a, before);
    rec.set(add.a, count);
    rec.js_skip = Some(Skip::Join(store.next));
    Ok(true)
}
