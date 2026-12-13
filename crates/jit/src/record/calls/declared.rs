//! Calls of natives declared leaves (`MethodDef::as_leaf`, ADR 0223): one call of the boxed
//! body instead of `CALLG`.
//!
//! A leaf's boxed body runs no Python, inspects no frame and keeps the GIL, so compiled code
//! may call it as a helper with the declared effects ([`helpers::typed::leaf`]): no snapshot
//! write-back, the pc published only when the body may allocate or raise, an `ERRCHK` when it
//! may raise, and a pure or read-only body takes part in CSE and hoisting. The site guards
//! the callee's identity and its definition word, as a typed call does; a method
//! descriptor's receiver is guarded to its exact type unless the definition accepts any
//! receiver (`MethodDef::any_receiver`). Nothing here declines: the recorder fixed an arity
//! the body takes ([`descr::def_takes`]), so the call never leaves the trace on its own.
//! Such calls are not generic steps and do not count toward `mostly fallback`.

use core::ops::Range;

use abi::Value;
use objects::descr::{self, NativeEntry};
use objects::string::Str;
use objects::{BuiltinType, Gc, LeafArg, MethodDef};

use super::{Abort, Insn, RecResult, Recorder, guard_target, runtime, value_ref};
use crate::helpers;
use crate::ir::ops::conv_mode;
use crate::ir::{Field, IrOp, IrRef, IrType};
use crate::record::access::{guard_type_is, heap_ref, kptr};

/// The most positional arguments after the receiver a leaf call passes.
const MAX_ARGS: usize = 2;

/// Whether `def` is a leaf compiled code can call with `count` positional arguments after its
/// receiver, of the kinds its declaration lists (checked per call by [`LeafArg::accepts`]).
pub(super) fn callable(def: &MethodDef, count: usize) -> bool {
    def.leaf.is_some_and(|leaf| leaf.args.is_empty() || count <= leaf.args.len())
        && count <= MAX_ARGS
        && descr::def_takes(def, count)
}

/// Whether `def` is a leaf a slot path ([`slot`]) can call with `count` arguments after the
/// receiver: one taking any value at those positions, as the slot paths pass refs of
/// operands they guarded themselves, and exposing no frame ([`exposes_frames`]: a slot is
/// reached from inlined frames and frames with unpublished cells alike, and an operator's
/// `NotImplemented` exit runs its body again).
pub(super) fn slot_callable(def: &MethodDef, count: usize) -> bool {
    callable(def, count)
        && def.leaf.is_some_and(|leaf| {
            !exposes_frames(leaf.effects) && leaf.args.iter().take(count).all(|&kind| kind == LeafArg::Any)
        })
}

/// Whether a leaf with `effects` lets other code look at the running thread's frames: it
/// runs Python (`CALLBACKS`) or releases the GIL to other threads (`YIELDS`).
pub(super) const fn exposes_frames(effects: objects::SigEffects) -> bool {
    effects.contains(objects::SigEffects::CALLBACKS) || effects.contains(objects::SigEffects::YIELDS)
}

/// The declared kind of `def`'s argument `index`.
fn kind(def: &MethodDef, index: usize) -> LeafArg {
    def.leaf.and_then(|leaf| leaf.args.get(index).copied()).unwrap_or(LeafArg::Any)
}

/// The boxed argument in `slot`, its kind `kind` guarded ([`LeafArg::accepts`] held at
/// recording).
fn argument(rec: &mut Recorder, slot: usize, kind: LeafArg) -> RecResult<IrRef> {
    match kind {
        LeafArg::Any => {}
        LeafArg::Int { min, max } => {
            let number = rec.get(slot)?;
            if rec.ty(number).base() != IrType::INT {
                return Err(Abort("leaf int argument is not an immediate int"));
            }
            // Every immediate is inside `i64`; narrower bounds are guarded.
            let payload = -(1_i64 << 46)..(1_i64 << 46);
            if min > payload.start || max < payload.end {
                let raw = rec.emit(IrOp::CONV, IrType::I64, number.0, conv_mode(IrType::INT, IrType::I64))?;
                if min > payload.start {
                    let bound = rec.ki64(min)?;
                    rec.guard(IrOp::GE, raw, bound)?;
                }
                if max < payload.end {
                    let bound = rec.ki64(max)?;
                    rec.guard(IrOp::LE, raw, bound)?;
                }
            }
        }
        LeafArg::Number => {
            let number = rec.get(slot)?;
            if !matches!(rec.ty(number).base(), IrType::INT | IrType::FLT) {
                return Err(Abort("leaf number argument is no int or float"));
            }
        }
        LeafArg::Str => {
            let text = rec.get(slot)?;
            if rec.ty(text).base() != IrType::STR {
                return Err(Abort("leaf str argument is no exact str"));
            }
        }
        LeafArg::Bytes { max_len } => {
            let object = exact_bytes(rec, slot)?;
            if max_len != u32::MAX {
                let len = rec.emit(IrOp::FLOAD, IrType::I64, object.0, Field::BytesLen as u16)?;
                let bound = rec.ki64(i64::from(max_len))?;
                rec.guard(IrOp::LE, len, bound)?;
            }
        }
        LeafArg::StrOrBytes if Gc::<Str>::exact(rec.value(slot)).is_some() => {
            return argument(rec, slot, LeafArg::Str);
        }
        LeafArg::StrOrBytes => {
            exact_bytes(rec, slot)?;
        }
    }
    value_ref(rec, slot)
}

/// Whether `def`'s leaf may be called at the recording's depth: one that runs Python or may
/// release the GIL ([`exposes_frames`]) lets other code look at this thread's frames, which
/// inlined frames are not, so only at inline depth 0 (as typed calls with callbacks).
fn here(rec: &Recorder, def: &MethodDef) -> bool {
    let exposes = def.leaf.is_some_and(|leaf| exposes_frames(leaf.effects));
    // Such a call publishes the frame as a Python-running helper does (`helpers::call`).
    !exposes || (rec.depth() == 0 && !rec.has_recorded_cell() && !rec.has_virtual_js_locals())
}

/// The object in `slot`, its type guarded to be exactly `bytes`.
fn exact_bytes(rec: &mut Recorder, slot: usize) -> RecResult<IrRef> {
    let object = heap_ref(rec, slot)?.ok_or(Abort("leaf bytes argument is an immediate"))?;
    let bytes = runtime(rec).ty(BuiltinType::Bytes);
    guard_type_is(rec, object, bytes)?;
    Ok(object)
}

/// Records the call of `callee` (in `callee_slot`, resolved to `entry`) with the positional
/// arguments in `args` as a call of its leaf body; `Ok(false)`, with nothing emitted, when its
/// definition declares no leaf or the call does not qualify.
///
/// # Errors
/// As [`Recorder::emit`].
pub(super) fn record(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    entry: NativeEntry,
    args: Range<usize>,
) -> RecResult<bool> {
    let (def, receiver_slot, rest) = match entry {
        NativeEntry::Bound { def, .. } => (def, None, args),
        NativeEntry::Unbound { def, owner } => {
            let Some(receiver) = args.clone().next() else { return Ok(false) };
            let ty = runtime(rec).type_of(rec.value(receiver));
            if !def.any_receiver && !descr::receiver_fits(ty, owner) {
                return Ok(false);
            }
            (def, Some(receiver), receiver + 1..args.end)
        }
    };
    if !callable(def, rest.len()) || !here(rec, def) {
        return Ok(false);
    }
    let rt = runtime(rec);
    if !rest.clone().enumerate().all(|(index, slot)| kind(def, index).accepts(rt, rec.value(slot))) {
        return Ok(false);
    }
    let Some(id) = helpers::typed::leaf(def) else { return Ok(false) };
    guard_target(rec, callee_slot, callee, def)?;
    let receiver = match (entry, receiver_slot) {
        (NativeEntry::Bound { bound, .. }, _) => rec.constant(bound)?,
        (_, Some(slot)) => receiver(rec, def, slot)?,
        (NativeEntry::Unbound { .. }, None) => unreachable!("an unbound call has a receiver"),
    };
    let mut values = [IrRef::NONE; MAX_ARGS];
    for (index, (value, slot)) in values.iter_mut().zip(rest.clone()).enumerate() {
        *value = argument(rec, slot, kind(def, index))?;
    }
    let result = call(rec, id, def, receiver, rest.len(), values)?;
    rec.set(insn.a, result);
    Ok(true)
}

/// The receiver in `slot` of a method descriptor's leaf: its exact type guarded when the
/// definition checks receivers (a subclass may override nothing the body reads, but the
/// guard keeps the recorded receiver check valid), as a boxed value.
fn receiver(rec: &mut Recorder, def: &MethodDef, slot: usize) -> RecResult<IrRef> {
    if !def.any_receiver {
        let object = rec.get(slot)?;
        if rec.ty(object).base() == IrType::OBJ {
            let ty = runtime(rec).type_of(rec.value(slot));
            guard_type_is(rec, object, ty)?;
        }
    }
    value_ref(rec, slot)
}

/// Emits the call of leaf row `id` of `def` with `receiver` and the first `count` of `args`.
fn call(
    rec: &mut Recorder,
    id: crate::ir::CallId,
    def: &'static MethodDef,
    receiver: IrRef,
    count: usize,
    args: [IrRef; MAX_ARGS],
) -> RecResult<IrRef> {
    let address = kptr(rec, core::ptr::from_ref(def).addr())?;
    let count = rec.ki64(count as i64)?;
    helpers::call(rec, id, &[address, receiver, count, args[0], args[1]])
}

/// A native slot's leaf body called with `receiver` (already guarded by its type, which pins
/// the slot) and `args`: [`super::trace_slot`]'s path for a leaf. `None` when `slot` is no
/// leaf method descriptor taking that many arguments.
///
/// # Errors
/// As [`Recorder::emit`].
pub(super) fn slot(
    rec: &mut Recorder,
    slot: Value,
    receiver: IrRef,
    args: &[IrRef],
) -> RecResult<Option<IrRef>> {
    let Some(NativeEntry::Unbound { def, .. }) = descr::native_entry(slot) else { return Ok(None) };
    if !slot_callable(def, args.len()) {
        return Ok(None);
    }
    let Some(id) = helpers::typed::leaf(def) else { return Ok(None) };
    let function = rec.kobj(slot)?;
    super::guard_definition(rec, function, def)?;
    let receiver = rec.boxed(receiver)?;
    let mut values = [IrRef::NONE; MAX_ARGS];
    for (value, &arg) in values.iter_mut().zip(args) {
        *value = rec.boxed(arg)?;
    }
    call(rec, id, def, receiver, args.len(), values).map(Some)
}

/// The leaf body of the native function `function` called with no arguments, as a call
/// without `this` runs it: its bound receiver alone, under a guard of its definition. The
/// caller fixed the function's identity. `None`, with nothing emitted, when it is no bound
/// native declared a leaf for that call, or one that takes `this` first.
///
/// # Errors
/// As [`Recorder::emit`].
pub(super) fn bound(rec: &mut Recorder, function: Value) -> RecResult<Option<IrRef>> {
    let Some(NativeEntry::Bound { def, bound }) = descr::native_entry(function) else { return Ok(None) };
    if def.js_receiver || !slot_callable(def, 0) {
        return Ok(None);
    }
    let Some(id) = helpers::typed::leaf(def) else { return Ok(None) };
    let callee = rec.kobj(function)?;
    super::guard_definition(rec, callee, def)?;
    let receiver = rec.constant(bound)?;
    let receiver = rec.boxed(receiver)?;
    call(rec, id, def, receiver, 0, [IrRef::NONE; MAX_ARGS]).map(Some)
}
