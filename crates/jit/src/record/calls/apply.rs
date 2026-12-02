//! Unpack a short argument list only when all of its reads are unobservable.

use core::ops::Range;

use abi::Value;
use objects::descr::{self, NativeEntry};
use objects::{Gc, MethodDef};
use vm::function::Function;
use vm::js_runtime::apply::{ApplySource, MAX_PACKED_APPLY, length_key};

use super::{Insn, JsInputs, RecResult, Recorder, access, guard_target, inline_js, intrinsic, js_leaf, runtime, runtime_mut, typed};
use crate::ir::{Field, IrOp, IrRef, IrType};
use crate::record::js;

/// The recorded value and live ref of an unpacked argument.
#[derive(Clone, Copy)]
pub(super) struct Argument(pub Value, pub IrRef);

impl Argument {
    /// Observe the primitive kind without permitting an object coercion on a later iteration.
    pub(super) fn primitive(self, rec: &mut Recorder) -> RecResult<IrRef> {
        let ty = crate::record::value_type(self.0);
        if matches!(ty, IrType::VAL | IrType::TRUE | IrType::FALSE | IrType::NONE) {
            let actual = rec.boxed(self.1)?;
            super::guard_identity(rec, actual, self.0)?;
            rec.constant(self.0)
        } else {
            self.typed(rec, ty)
        }
    }

    /// A tag-guarded operand for a native entry that requires a particular representation.
    pub(super) fn typed(self, rec: &mut Recorder, ty: IrType) -> RecResult<IrRef> {
        if rec.ty(self.1) == ty {
            return Ok(self.1);
        }
        let boxed = rec.boxed(self.1)?;
        rec.emit(IrOp::UNBOX, ty.guarded(), boxed.0, 0)
    }
}

/// Trace a call through the exact apply builtin, retaining the native on a source or
/// target whose argument binding cannot be proved.
pub(super) fn record(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    def: &'static MethodDef,
    mut args: Range<usize>,
) -> RecResult<bool> {
    let Some(target_slot) = args.next() else { return Ok(false) };
    let target = rec.value(target_slot);
    let function = Gc::<Function>::exact(target).and_then(|f| f.reference_window().map(|(shift, params)| (f, shift == 1, params)));
    let native = descr::native_entry(target);
    if function.is_none() && native.is_none() {
        return Ok(false);
    }
    let this_slot = args.next();
    let source_slot = args.next();
    let source = source_slot.map_or(Value::UNDEFINED, |slot| rec.value(slot));
    let Some(pack) = ApplySource::of(runtime_mut(rec), source, def.js_receiver) else { return Ok(false) };

    guard_target(rec, callee_slot, callee, def)?;
    let count = pack.count();
    let mut inputs = [IrRef::NONE; MAX_PACKED_APPLY + 1];
    let copied = function.map_or(count, |(_, recv, params)| count.min(params - usize::from(recv)));
    if !read_source(rec, source_slot, source, pack, &mut inputs[1..=copied])? {
        return Ok(false);
    }
    if let Some((function, receiver, _)) = function {
        if receiver {
            inputs[0] = this_argument(rec, this_slot)?.1;
        }
        let actual = rec.get(target_slot)?;
        let bound = &inputs[usize::from(!receiver)..=copied];
        inline_js(rec, function, actual, insn.b, JsInputs::Packed(bound), receiver)?;
        return Ok(true);
    }

    let entry = native.expect("native apply target");
    let (inner, owner) = match entry {
        NativeEntry::Bound { def, .. } => (def, None),
        NativeEntry::Unbound { def, owner } => (def, Some(owner)),
    };
    let receiver = inner.js_receiver || owner.is_some();
    let mut unpacked = [Argument(Value::UNDEFINED, IrRef::NONE); MAX_PACKED_APPLY + 1];
    if receiver {
        unpacked[0] = this_argument(rec, this_slot)?;
    }
    for (index, &r) in inputs[1..=count].iter().enumerate() {
        unpacked[index + 1] = Argument(pack.get(runtime_mut(rec), index), r);
    }
    let given = &unpacked[usize::from(!receiver)..=count];
    guard_target(rec, target_slot, target, inner)?;
    let result = if let Some(r) = intrinsic::packed(rec, inner, given)? {
        r
    } else if let Some(r) = js_leaf::packed(rec, target, given)? {
        r
    } else if let Some(r) = typed::packed(rec, inner, owner, given)? {
        r
    } else {
        return Ok(false);
    };
    rec.set(insn.a, result);
    Ok(true)
}

fn this_argument(rec: &mut Recorder, slot: Option<usize>) -> RecResult<Argument> {
    if let Some(slot) = slot {
        return Ok(Argument(rec.value(slot), rec.get_val(slot)?));
    }
    Ok(Argument(Value::UNDEFINED, rec.kval(Value::UNDEFINED)?))
}

fn read_source(
    rec: &mut Recorder,
    slot: Option<usize>,
    source: Value,
    pack: ApplySource,
    out: &mut [IrRef],
) -> RecResult<bool> {
    let Some(slot) = slot else { return Ok(true) };
    match pack {
        ApplySource::Empty => { rec.get(slot)?; }
        ApplySource::List(_, count) => {
            let object = rec.get(slot)?;
            if !source.is_list() {
                access::guard_type_is(rec, object, runtime(rec).type_of(source))?;
                let key = length_key(runtime(rec));
                // The runtime proof chose an arguments object without property storage.
                // Guard that the trailing dict field is still unbound.
                if !access::unshadowed_inline(rec, object, source, key)? {
                    return Ok(false);
                }
            }
            access::guard_dense_elements(rec, object)?;
            let len = rec.emit(IrOp::FLOAD, IrType::I64, object.0, Field::ListLen as u16)?;
            let expected = rec.ki64(count as i64)?;
            rec.guard(IrOp::EQ, len, expected)?;
            if !out.is_empty() {
                let items = rec.emit(IrOp::FLOAD, IrType::PTR, object.0, Field::ListItems as u16)?;
                for (i, operand) in out.iter_mut().enumerate() {
                    let at = rec.ki64(i as i64)?;
                    let at = access::aref(rec, items, at)?;
                    *operand = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
                }
            }
        }
        ApplySource::Typed(_, count) => return js::typed::apply_items(rec, slot, source, count, out),
    }
    Ok(true)
}
