//! RegExp `exec` match arrays kept virtual (jit-ir.md §5.6): an intrinsic `exec` of a plain
//! `RegExp` on a string leaves its match as positions in a buffer of the thread
//! (`js_regexp_find`), which the trace reads at once, and its array as a `NEWMATCH` the sink
//! pass removes when nothing but snapshots uses it. An exit, or an escape the trace keeps,
//! makes the array again from the payload, the subject and the starting `lastIndex`
//! (deterministically the same match). While the array is virtual and nothing else has used
//! it, `m[i]`, `m.index`, `m.input`, `m.length` and a `groups` that is `undefined` read the
//! positions and the subject: group `i` a slice of the subject, or `undefined` for a group
//! that did not take part (each guarded as recorded). Any other instruction that uses the
//! array forgets it ([`forget_used`]): a store into it, a call that receives it, a box, or a
//! generic step that may write the frame's objects.

use abi::Value;
use objects::Gc;
use objects::string::{self, Str};

use crate::helpers::{self, natives};
use crate::record::{Insn, RecResult, Recorder, access};
use crate::ir::ops::XLOAD_VOLATILE;
use crate::record::access::XLOAD_WORD;
use crate::ir::ops::conv_mode;
use crate::ir::{Field, IrOp, IrRef, IrType, Operand};

/// A virtual match array and what its reads are made of.
#[derive(Clone, Debug)]
pub(crate) struct VirtualMatch {
    /// The `NEWMATCH`.
    array: IrRef,
    /// The subject (`str`).
    text: IrRef,
    /// The start and end of every group (`i64`, -1 for a group that did not take part), the
    /// whole match first.
    positions: Vec<IrRef>,
    /// What the recorded search found at each position: which groups took part.
    recorded: Vec<i64>,
    /// The program has named groups: `groups` is an object only the real array holds.
    named: bool,
    /// The recorded subject was one byte wide: its groups are cut by `js_str_range`, the
    /// width guarded at each cut.
    narrow: bool,
}

/// Drops the virtual arrays instruction `op op1 op2` uses as a reference operand.
pub(in crate::record) fn forget_used(rec: &mut Recorder, op: IrOp, op1: u16, op2: u16) {
    let info = op.info();
    let uses = |array: IrRef| {
        (info.op1 == Operand::Ref && op1 == array.0) || (info.op2 == Operand::Ref && op2 == array.0)
    };
    rec.virtual_matches.retain(|virtual_match| !uses(virtual_match.array));
}

/// Forgets every virtual array: a generic step or a callback may write any object the frame
/// reaches.
pub(in crate::record) fn forget_all(rec: &mut Recorder) {
    rec.virtual_matches.clear();
}

/// The intrinsic `exec` of a plain `RegExp` on a string (the receiver `object`, guarded by its
/// caller as `vm::js_runtime::regexp_direct_plan` asks, with the compiled `payload`, the integer
/// `index` and its `start` widening, and the `lastIndex` field at `field` of a `stateful`
/// program) with its array kept virtual: the search's positions read from the buffer, the
/// outcome the recording saw guarded (a match or none), a stateful program's `lastIndex`
/// written by the trace, and the `NEWMATCH` made from the same start. `None` (nothing emitted)
/// for a program with more groups than the buffer holds.
#[expect(clippy::too_many_arguments, reason = "the guarded parts of one plan")]
pub(in crate::record) fn exec(
    rec: &mut Recorder,
    payload: Value,
    text: (IrRef, Gc<Str>),
    index: (IrRef, i64),
    start: IrRef,
    field: IrRef,
    stateful: bool,
) -> RecResult<Option<IrRef>> {
    let Some((count, named)) = vm::js_runtime::regexp_match_shape(payload) else {
        return Ok(None);
    };
    // What this search finds now: the recording follows the same outcome, guarded. The
    // search is pure (it writes only the thread's buffer, copied out here).
    let found = vm::js_runtime::regexp_direct_find(payload, text.1, index.1);
    // SAFETY: `regexp_direct_find` leaves `count` positions (at most `REGEXP_MATCH_POSITIONS`)
    // in this thread's buffer, which no other call has touched since.
    let recorded = unsafe { core::slice::from_raw_parts(found, count) }.to_vec();
    let constant = rec.kobj(payload)?;
    let boxed = rec.boxed(constant)?;
    let buffer = helpers::call(rec, natives::JS_REGEXP_FIND, &[boxed, text.0, start])?;
    let mut positions = Vec::with_capacity(count);
    for k in 0..count {
        let offset = rec.ki64(i64::try_from(8 * k).unwrap_or(i64::MAX))?;
        let at = rec.emit(IrOp::ADD, IrType::PTR, buffer.0, offset.0)?;
        positions.push(rec.emit(IrOp::XLOAD, IrType::I64, at.0, XLOAD_WORD | XLOAD_VOLATILE)?);
    }
    let zero = rec.ki64(0)?;
    if recorded[0] < 0 {
        rec.guard(IrOp::LT, positions[0], zero)?;
        if stateful {
            let reset = access::narrow(rec, zero)?;
            rec.emit(IrOp::ISTORE, IrType::NIL, field.0, reset.0)?;
        }
        return rec.kval(Value::NONE).map(Some);
    }
    rec.guard(IrOp::GE, positions[0], zero)?;
    // The array, made again from the same start when it escapes or an exit needs it. Its
    // allocation guard exits before `lastIndex` changes: the interpreter runs `exec` again.
    let chain = rec.emit(IrOp::CARG, IrType::NIL, constant.0, text.0.0)?;
    let chain = rec.emit(IrOp::CARG, IrType::NIL, chain.0, index.0.0)?;
    let array = rec.emit(IrOp::NEWMATCH, IrType::LIST.guarded(), chain.0, 0)?;
    if stateful {
        let end = access::narrow(rec, positions[1])?;
        rec.emit(IrOp::ISTORE, IrType::NIL, field.0, end.0)?;
    }
    // (A recording rolled back past an earlier one may have reused its reference.)
    rec.virtual_matches.retain(|earlier| earlier.array < array);
    let narrow = string::unit_width(text.1) == 1;
    rec.virtual_matches.push(VirtualMatch { array, text: text.0, positions, recorded, named, narrow });
    Ok(Some(array))
}

/// The virtual array `r` is, while nothing else has used it.
fn find(rec: &Recorder, r: IrRef) -> Option<VirtualMatch> {
    if r.is_const() || r >= rec.ir.nins() || rec.ir.op(r) != IrOp::NEWMATCH {
        return None;
    }
    rec.virtual_matches.iter().rev().find(|virtual_match| virtual_match.array == r).cloned()
}

/// Group `group` of `virtual_match`: `undefined` when the recorded search left it out (guarded
/// out), else the subject's slice between its positions (guarded in).
fn group(rec: &mut Recorder, virtual_match: &VirtualMatch, group: usize) -> RecResult<IrRef> {
    let (start, end) = (virtual_match.positions[2 * group], virtual_match.positions[2 * group + 1]);
    let zero = rec.ki64(0)?;
    if virtual_match.recorded[2 * group] < 0 {
        rec.guard(IrOp::LT, start, zero)?;
        return rec.kval(Value::UNDEFINED);
    }
    rec.guard(IrOp::GE, start, zero)?;
    if virtual_match.narrow {
        // UTF-16 positions are unit indices of a one-byte subject, and the search's own
        // (`0 <= start <= end <= length`): the cut needs no clamping.
        let state = rec.emit(IrOp::FLOAD, IrType::U32, virtual_match.text.0, Field::StrState as u16)?;
        let state = rec.emit(IrOp::CONV, IrType::I64, state.0, conv_mode(IrType::U32, IrType::I64))?;
        let wide = rec.ki64(6)?;
        let width = rec.emit(IrOp::BAND, IrType::I64, state.0, wide.0)?;
        rec.guard(IrOp::EQ, width, zero)?;
        return helpers::call(rec, natives::JS_STR_RANGE, &[virtual_match.text, start, end]);
    }
    helpers::call(rec, natives::JS_STR_SLICE, &[virtual_match.text, start, end])
}

/// `R[A] = R[B][R[C]]` of a virtual match array and an integer key inside it: the group the key
/// names (the key guarded to its recorded value). `false`, nothing emitted, for anything else.
pub(in crate::record) fn get_elem(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let key = rec.value(insn.c);
    if !key.is_int() || rec.virtual_matches.is_empty() {
        return Ok(false);
    }
    let Some(virtual_match) = rec.peek(insn.b).and_then(|array| find(rec, array)) else { return Ok(false) };
    let Some(k) = usize::try_from(key.as_int()).ok().filter(|&k| 2 * k < virtual_match.positions.len()) else {
        return Ok(false);
    };
    let key_ref = rec.get(insn.c)?;
    if rec.ty(key_ref) != IrType::INT {
        return Ok(false);
    }
    if !key_ref.is_const() {
        let expected = rec.kint(key.as_int())?;
        rec.guard(IrOp::EQ, key_ref, expected)?;
    }
    let value = group(rec, &virtual_match, k)?;
    rec.set(insn.a, value);
    Ok(true)
}

/// `R[A] = R[B].name` of a virtual match array for its own `index`, `input`, `length`, or a
/// `groups` that is `undefined` (no named groups). `false`, nothing emitted, for anything else.
pub(in crate::record) fn get_prop(rec: &mut Recorder, insn: &Insn, name: Gc<Str>) -> RecResult<bool> {
    if rec.virtual_matches.is_empty() {
        return Ok(false);
    }
    let Some(virtual_match) = rec.peek(insn.b).and_then(|array| find(rec, array)) else { return Ok(false) };
    let value = match string::narrow_units(&name) {
        Some(b"index") => access::narrow(rec, virtual_match.positions[0])?,
        Some(b"input") => virtual_match.text,
        Some(b"length") => rec.kint(i64::try_from(virtual_match.positions.len() / 2).unwrap_or(i64::MAX))?,
        Some(b"groups") if !virtual_match.named => rec.kval(Value::UNDEFINED)?,
        _ => return Ok(false),
    };
    rec.set(insn.a, value);
    Ok(true)
}
