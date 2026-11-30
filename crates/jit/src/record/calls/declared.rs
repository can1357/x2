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
use objects::MethodDef;

use super::{Insn, RecResult, Recorder, guard_target, runtime, value_ref};
use crate::helpers;
use crate::ir::{IrRef, IrType};
use crate::record::access::{guard_type_is, kptr};

/// The most positional arguments after the receiver a leaf call passes.
const MAX_ARGS: usize = 2;

/// Whether `def` is a leaf compiled code can call with `count` positional arguments after its
/// receiver.
pub(super) fn callable(def: &MethodDef, count: usize) -> bool {
    def.leaf.is_some() && count <= MAX_ARGS && descr::def_takes(def, count)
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
    if !callable(def, rest.len()) {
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
    for (value, slot) in values.iter_mut().zip(rest.clone()) {
        *value = value_ref(rec, slot)?;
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
    if !callable(def, args.len()) {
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
