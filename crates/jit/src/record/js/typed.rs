//! Typed arrays (`ECMAScript` integer-indexed exotic objects) of every class, subclasses such
//! as Node's `Buffer` included: numeric keys never consult the class or its prototypes.
//!
//! Fixed-length views of the 8-, 16- and 32-bit integer kinds and the 32- and 64-bit floats read and write
//! their elements in native code: a class guard fixes the payload layout and the element kind,
//! a flags guard excludes length-tracking, pending and (for writes) readonly views, and
//! `byte_end <= backing.byte_len` proves the view lies inside its buffer (a detach sets the
//! length to 0), before `ABC` checks the index against the element count. The backing cell's
//! fields are reloaded after every call (a resize, transfer or detach is a call), the view's
//! own fields never change. `Float16Array`, `Uint8ClampedArray` float stores,
//! length-tracking views and non-number stored values keep the non-coercive helpers.

use abi::Value;
use vm::js_runtime::buffers::{self, BackingCell, ElemKind, JsTypedArray, VIEW_LENGTH_TRACKING, VIEW_PENDING};
use vm::js_runtime::typed_array::{self, Member, MemberPlan};

use super::{JsType, Operand, conv, guard_type, i64_to_int, int32_input, typed_receiver};
use crate::helpers::{self, ir_ok, members};
use crate::ir::field::Field;
use crate::ir::ops::conv_mode;
use crate::ir::{CallId, IrOp, IrRef, IrType};
use crate::record::{Abort, Insn, RecResult, Recorder, access};

/// The Number-kind payload of a typed array of any class.
pub(super) fn number_array(object: &Value) -> Option<&JsTypedArray> {
    buffers::typed_array(object).filter(|array| !array.kind().is_bigint())
}

/// The raw element type of a kind with native access; `None` for the helper kinds.
pub(super) fn element_type(kind: ElemKind) -> Option<IrType> {
    Some(match kind {
        ElemKind::I8 | ElemKind::U8 | ElemKind::U8Clamped => IrType::U8,
        ElemKind::I16 | ElemKind::U16 => IrType::U16,
        ElemKind::I32 => IrType::I32,
        ElemKind::U32 | ElemKind::F32 => IrType::U32,
        ElemKind::F64 => IrType::FLT,
        ElemKind::F16 | ElemKind::BigI64 | ElemKind::BigU64 => return None,
    })
}

/// Whether a view with `flags` has a fixed length in an initialized object.
pub(super) const fn fixed_length(flags: u8) -> bool {
    flags & (VIEW_LENGTH_TRACKING | VIEW_PENDING) == 0
}

/// Guards the view's flags to their recorded value.
pub(super) fn guard_flags(rec: &mut Recorder, receiver: IrRef, flags: u8) -> RecResult<()> {
    let loaded = rec.emit(IrOp::FLOAD, IrType::U8, receiver.0, Field::JsTaFlags as u16)?;
    let expected = ir_ok(rec.ir().k32(IrType::U8, u32::from(flags)))?;
    rec.guard(IrOp::EQ, loaded, expected)
}

/// The view's backing cell, after guarding that the whole view lies inside the buffer's
/// visible bytes (false once the buffer is detached or shrank below the view): per view, or,
/// before the trace calls anything, by [`no_shrink`] for every view at once.
pub(super) fn guard_live(rec: &mut Recorder, receiver: IrRef) -> RecResult<IrRef> {
    let cell = rec.emit(IrOp::FLOAD, IrType::PTR, receiver.0, Field::JsTaCell as u16)?;
    if no_shrink(rec)? {
        return Ok(cell);
    }
    guard_backing_state(rec, cell, IrOp::NE, BackingCell::DETACHED_STATE)?;
    let available = rec.emit(IrOp::FLOAD, IrType::I64, cell.0, Field::BackingByteLen as u16)?;
    let end = rec.emit(IrOp::FLOAD, IrType::I64, receiver.0, Field::JsTaByteEnd as u16)?;
    rec.guard(IrOp::ULE, end, available)?;
    Ok(cell)
}

fn guard_backing_state(rec: &mut Recorder, cell: IrRef, op: IrOp, state: u8) -> RecResult<()> {
    let loaded = rec.emit(IrOp::FLOAD, IrType::U8, cell.0, Field::BackingState as u16)?;
    let expected = ir_ok(rec.ir().k32(IrType::U8, u32::from(state)))?;
    rec.guard(op, loaded, expected)
}

/// Guards that no backing cell has shrunk when the trace has not called anything that can
/// shrink one. Every initialized fixed-length view is then inside its buffer. False, without
/// guards, when the flag is set or an earlier call may have changed it.
pub(super) fn no_shrink(rec: &mut Recorder) -> RecResult<bool> {
    let ir = rec.ir();
    if buffers::bounds_shrunk() || ir.chain(IrOp::CALLG).0 != 0 {
        return Ok(false);
    }
    let mut call = ir.chain(IrOp::CALLS);
    while call.0 != 0 {
        let ins = ir.ins(call);
        if !helpers::info(CallId(ins.op2)).effects.keeps_versions() {
            return Ok(false);
        }
        call = IrRef(ins.prev);
    }
    let flag = access::kptr(rec, buffers::bounds_shrunk_flag() as usize)?;
    let shrunk = rec.emit(IrOp::XLOAD, IrType::U8, flag.0, crate::ir::ops::XLOAD_READONLY)?;
    let zero = ir_ok(rec.ir().k32(IrType::U8, 0))?;
    rec.guard(IrOp::EQ, shrunk, zero)?;
    rec.note_view_bounds();
    Ok(true)
}

/// The fixed element count.
pub(super) fn length(rec: &mut Recorder, receiver: IrRef) -> RecResult<IrRef> {
    rec.emit(IrOp::FLOAD, IrType::I64, receiver.0, Field::JsTaLength as u16)
}

/// The key as an `i64` index (unchecked) with its recorded value: an int, or a float holding
/// an immediate-range integer (`-0` is index 0); `None` for every other key.
pub(super) fn index(rec: &mut Recorder, key: Operand) -> RecResult<Option<(IrRef, i64)>> {
    let seen = key.value(rec);
    let recorded = if seen.is_int() {
        seen.as_int()
    } else if seen.is_float() && seen.as_f64().trunc() == seen.as_f64()
        && let Some(int) = Value::int(seen.as_f64() as i64)
    {
        int.as_int()
    } else {
        return Ok(None);
    };
    let mut r = key.load(rec)?;
    if rec.ty(r) == IrType::FLT {
        r = rec.emit(IrOp::CONV, IrType::INT.guarded(), r.0, conv_mode(IrType::FLT, IrType::INT))?;
    }
    Ok(Some((conv(rec, r, IrType::INT, IrType::I64)?, recorded)))
}

/// The address of element `index` (checked) of the live view `receiver` of `kind`.
pub(super) fn element(rec: &mut Recorder, receiver: IrRef, kind: ElemKind, index: IrRef) -> RecResult<IrRef> {
    let (first, count) = elements(rec, receiver)?;
    checked_element_address(rec, first, count, kind, index)
}

/// Scales `index` into the already-resolved view after its unsigned bounds check.
pub(super) fn checked_element_address(rec: &mut Recorder, first: IrRef, count: IrRef, kind: ElemKind, index: IrRef) -> RecResult<IrRef> {
    rec.guard(IrOp::ABC, count, index)?;
    element_address(rec, first, kind, index)
}

/// The address of element `index` after the caller has checked its bounds.
pub(super) fn element_address(rec: &mut Recorder, first: IrRef, kind: ElemKind, index: IrRef) -> RecResult<IrRef> {
    if kind.shift() == 3 {
        // AREF is base + index * 8: both backends can use a scaled memory operand.
        return rec.emit(IrOp::AREF, IrType::PTR, first.0, index.0);
    }
    let bytes = match kind.shift() {
        0 => index,
        shift => {
            let shift = rec.ki64(i64::from(shift))?;
            rec.emit(IrOp::BSHL, IrType::I64, index.0, shift.0)?
        }
    };
    rec.emit(IrOp::ADD, IrType::PTR, first.0, bytes.0)
}

/// The address of the first element and the element count of the live view `receiver`.
pub(super) fn elements(rec: &mut Recorder, receiver: IrRef) -> RecResult<(IrRef, IrRef)> {
    let cell = guard_live(rec, receiver)?;
    let count = length(rec, receiver)?;
    let offset = rec.emit(IrOp::FLOAD, IrType::I64, receiver.0, Field::JsTaByteOffset as u16)?;
    let first = first_element(rec, cell, offset)?;
    Ok((first, count))
}

fn first_element(rec: &mut Recorder, cell: IrRef, offset: IrRef) -> RecResult<IrRef> {
    let data = rec.emit(IrOp::FLOAD, IrType::PTR, cell.0, Field::BackingData as u16)?;
    rec.emit(IrOp::ADD, IrType::PTR, data.0, offset.0)
}

/// Resolves a live initialized span, including the current count of a private tracking view.
pub(super) fn copy_view(rec: &mut Recorder, array: &JsTypedArray, receiver: IrRef) -> RecResult<(IrRef, IrRef)> {
    if fixed_length(array.flags()) {
        return view(rec, array, receiver);
    }
    guard_flags(rec, receiver, array.flags())?;
    let cell = guard_live(rec, receiver)?;
    // A shared grow can change its count without updating this cell's local length.
    guard_backing_state(rec, cell, IrOp::EQ, BackingCell::PRIVATE_STATE)?;
    let available = rec.emit(IrOp::FLOAD, IrType::I64, cell.0, Field::BackingByteLen as u16)?;
    let offset = rec.emit(IrOp::FLOAD, IrType::I64, receiver.0, Field::JsTaByteOffset as u16)?;
    let bytes = rec.emit(IrOp::SUB, IrType::I64, available.0, offset.0)?;
    let count = if array.kind().shift() == 0 {
        bytes
    } else {
        let shift = rec.ki64(i64::from(array.kind().shift()))?;
        rec.emit(IrOp::BSHR, IrType::I64, bytes.0, shift.0)?
    };
    Ok((first_element(rec, cell, offset)?, count))
}

/// Reads the element at `at` as the interpreter's Number: an immediate int for the integer
/// kinds, a canonical float for the float kinds, never a tagged `Value` read from its bytes.
pub(super) fn load(rec: &mut Recorder, kind: ElemKind, ty: IrType, at: IrRef) -> RecResult<IrRef> {
    let raw = rec.emit(IrOp::XLOAD, ty, at.0, ty.width().trailing_zeros() as u16)?;
    decode_number(rec, kind, ty, raw)
}

/// Decodes raw native-endian bits of an inline Number element.
pub(super) fn decode_number(rec: &mut Recorder, kind: ElemKind, ty: IrType, raw: IrRef) -> RecResult<IrRef> {
    match kind {
        ElemKind::F64 => return Ok(raw),
        ElemKind::F32 => return rec.emit(IrOp::F32UNPACK, IrType::FLT, raw.0, 0),
        _ => {}
    }
    integer_result(rec, kind, ty, raw)
}

/// The immediate Number corresponding to raw integer element bits.
pub(super) fn integer_result(rec: &mut Recorder, kind: ElemKind, ty: IrType, raw: IrRef) -> RecResult<IrRef> {
    let bias = match kind {
        ElemKind::I8 => 0x80,
        ElemKind::I16 => 0x8000,
        _ => return conv(rec, raw, ty, IrType::INT),
    };
    // Sign-extend: `(x ^ bias) - bias`, then the unguarded narrowing through `i32`.
    let wide = conv(rec, raw, ty, IrType::I64)?;
    let bias = rec.ki64(bias)?;
    let flipped = rec.emit(IrOp::BXOR, IrType::I64, wide.0, bias.0)?;
    let signed = rec.emit(IrOp::SUB, IrType::I64, flipped.0, bias.0)?;
    let low = conv(rec, signed, IrType::I64, IrType::I32)?;
    conv(rec, low, IrType::I32, IrType::INT)
}

/// Writes the Number `value` (`int` or `flt`) at `at` with the element conversion: `ToInt32`
/// wrapped to the width, clamping of an int for `Uint8ClampedArray`, rounding for binary32.
pub(super) fn store(rec: &mut Recorder, kind: ElemKind, ty: IrType, at: IrRef, value: IrRef) -> RecResult<()> {
    let bits = bits(rec, kind, ty, value)?;
    rec.emit(IrOp::XSTORE, IrType::NIL, at.0, bits.0)?;
    Ok(())
}

/// The element bits (of the raw type `ty`) [`store`] writes for the Number `value`.
pub(super) fn bits(rec: &mut Recorder, kind: ElemKind, ty: IrType, value: IrRef) -> RecResult<IrRef> {
    Ok(if matches!(kind, ElemKind::F32 | ElemKind::F64) {
        let number = if rec.ty(value) == IrType::INT {
            conv(rec, value, IrType::INT, IrType::FLT)?
        } else {
            value
        };
        if kind == ElemKind::F32 { rec.emit(IrOp::F32PACK, ty, number.0, 0)? } else { number }
    } else {
        let wide = if kind == ElemKind::U8Clamped {
            debug_assert_eq!(rec.ty(value), IrType::INT);
            let low = rec.kint(0)?;
            let high = rec.kint(255)?;
            let clamped = rec.emit(IrOp::MAX, IrType::INT, value.0, low.0)?;
            let clamped = rec.emit(IrOp::MIN, IrType::INT, clamped.0, high.0)?;
            conv(rec, clamped, IrType::INT, IrType::I64)?
        } else if rec.ty(value) == IrType::FLT {
            let low = rec.emit(IrOp::FTOI32, IrType::U32, value.0, 0)?;
            if ty == IrType::U32 {
                return Ok(low);
            }
            conv(rec, low, IrType::U32, IrType::I64)?
        } else {
            int32_input(rec, value)?
        };
        conv(rec, wide, IrType::I64, ty)?
    })
}

/// An element store of an if-converted arm (`diamond`): the checked address and the new
/// element bits, every guard already emitted; [`select_store`] or [`select_pair`] writes it
/// after the join.
#[derive(Clone, Copy)]
pub(super) struct ArmStore {
    receiver: IrRef,
    index: IrRef,
    at: IrRef,
    ty: IrType,
    bits: IrRef,
}

impl ArmStore {
    /// Whether `other` writes the same element (same view and index refs).
    pub(super) fn same_element(&self, other: &Self) -> bool {
        (self.receiver, self.index, self.ty) == (other.receiver, other.index, other.ty)
    }
}

/// The guarded view `receiver` of the Number-kind typed array `object`, writable or not, with
/// its element kind and raw type, when it is fixed-length, has a native kind and `recorded`
/// indexes an element of it. Its class and flags are guarded.
fn arm_view(
    rec: &mut Recorder,
    receiver: IrRef,
    object: Value,
    recorded: i64,
    store: bool,
) -> RecResult<Option<(ElemKind, IrType)>> {
    let Some(array) = number_array(&object) else { return Ok(None) };
    let (kind, flags, count) = (array.kind(), array.flags(), array.length());
    let Some(ty) = element_type(kind) else { return Ok(None) };
    let usable = if store { flags == 0 && !array.is_readonly() } else { fixed_length(flags) };
    if !usable || !usize::try_from(recorded).is_ok_and(|at| at < count) {
        return Ok(None);
    }
    access::guard_type_is(rec, receiver, access::runtime(rec).type_of(object))?;
    guard_flags(rec, receiver, flags)?;
    Ok(Some((kind, ty)))
}

/// Prepares `receiver[index] = value` for an if-converted arm: a fixed-length writable view
/// of a native kind, the `int` `index` (`recorded` in this recording) inside it, and a Number
/// `value` the element conversion takes natively. `None`, with nothing emitted, otherwise.
pub(super) fn arm_store(
    rec: &mut Recorder,
    receiver: IrRef,
    object: Value,
    index: IrRef,
    recorded: i64,
    value: IrRef,
) -> RecResult<Option<ArmStore>> {
    if number_array(&object).is_some_and(|array| array.kind() == ElemKind::U8Clamped) && rec.ty(value) != IrType::INT {
        return Ok(None);
    }
    let Some((kind, ty)) = arm_view(rec, receiver, object, recorded, true)? else { return Ok(None) };
    let wide = conv(rec, index, IrType::INT, IrType::I64)?;
    let at = element(rec, receiver, kind, wide)?;
    let bits = bits(rec, kind, ty, value)?;
    Ok(Some(ArmStore { receiver, index, at, ty, bits }))
}

/// `receiver[index]` for an if-converted arm, with the element's value in this recording:
/// the `int` `index` (`recorded`) inside the fixed-length view of a native kind.
pub(super) fn arm_load(
    rec: &mut Recorder,
    receiver: IrRef,
    object: Value,
    index: IrRef,
    recorded: i64,
) -> RecResult<Option<(IrRef, Value)>> {
    let Some((kind, ty)) = arm_view(rec, receiver, object, recorded, false)? else { return Ok(None) };
    let Some(array) = number_array(&object) else { return Ok(None) };
    let value = array.get(access::runtime_mut(rec), recorded as usize).map_err(|_| Abort("typed array element"))?;
    let wide = conv(rec, index, IrType::INT, IrType::I64)?;
    let at = element(rec, receiver, kind, wide)?;
    Ok(Some((load(rec, kind, ty, at)?, value)))
}

/// Guards that the view `receiver` (of `object`) does not share its buffer with the view of
/// `store`, whose receiver held `stored`: false, nothing emitted, when they share one now.
pub(super) fn apart(rec: &mut Recorder, store: &ArmStore, stored: Value, receiver: IrRef, object: Value) -> RecResult<bool> {
    let (Some(a), Some(b)) = (number_array(&stored), number_array(&object)) else { return Ok(false) };
    if a.shares_backing(b) {
        return Ok(false);
    }
    let x = rec.emit(IrOp::FLOAD, IrType::PTR, store.receiver.0, Field::JsTaCell as u16)?;
    let y = rec.emit(IrOp::FLOAD, IrType::PTR, receiver.0, Field::JsTaCell as u16)?;
    rec.guard(IrOp::NE, x, y)?;
    Ok(true)
}

/// Writes the arm's element when `cond` is `when`, else its own bits back: the raw element
/// is loaded, selected and stored, so the untaken arm's store changes nothing.
pub(super) fn select_store(rec: &mut Recorder, store: &ArmStore, cond: IrRef, when: bool) -> RecResult<()> {
    let ArmStore { at, ty, bits, .. } = *store;
    let old = rec.emit(IrOp::XLOAD, ty, at.0, ty.width().trailing_zeros() as u16)?;
    let (a, b) = if when { (bits, old) } else { (old, bits) };
    let pair = rec.emit(IrOp::CARG, IrType::NIL, a.0, b.0)?;
    let chosen = rec.emit(IrOp::SELECT, ty, cond.0, pair.0)?;
    rec.emit(IrOp::XSTORE, IrType::NIL, at.0, chosen.0)?;
    Ok(())
}

/// Writes one element both arms store ([`ArmStore::same_element`]): the fall-through arm's
/// bits when `cond` is not `sense`, else the jumping arm's.
pub(super) fn select_pair(rec: &mut Recorder, fall: &ArmStore, jump: &ArmStore, cond: IrRef, sense: bool) -> RecResult<()> {
    let (a, b) = if sense { (jump.bits, fall.bits) } else { (fall.bits, jump.bits) };
    let pair = rec.emit(IrOp::CARG, IrType::NIL, a.0, b.0)?;
    let chosen = rec.emit(IrOp::SELECT, fall.ty, cond.0, pair.0)?;
    rec.emit(IrOp::XSTORE, IrType::NIL, fall.at.0, chosen.0)?;
    Ok(())
}

/// Stage the VM's unbound descriptor with the actual typed-array receiver. The class
/// version covers its namespace/MRO, but not the instance's own properties or changes
/// to the kind prototype dict and its parent link; guard those independently.
pub(super) fn load_method(rec: &mut Recorder, insn: &Insn, object: Value, name: Value) -> RecResult<bool> {
    let Some(array) = buffers::typed_array(&object) else { return Ok(false) };
    let Some(plan) = typed_array::member_plan(access::runtime_mut(rec), object, name, true) else {
        return Ok(false);
    };
    let Member::Method(function) = plan.member else { return Ok(false) };
    let receiver = rec.get(insn.b)?;
    if !guard_member(rec, receiver, object, array, name, &plan)? {
        return Ok(false);
    }
    // Staged as the interpreter's method load stages it (`js_cache`'s `TypedMember` hit):
    // the method, then the receiver. A kind prototype's native method is an unbound
    // descriptor that takes the receiver as its first argument.
    let callee = rec.constant(function)?;
    rec.set(insn.a, callee);
    rec.set(insn.a + 2, receiver);
    Ok(true)
}

/// Guards a [`typed_array::member_plan`] hit on the typed array `receiver` (`object`, with
/// payload `array`, at record time) for `key`: the class version (its MRO, namespaces and
/// prototype views), the flags byte (no replaced `[[Prototype]]`, the recorded length mode),
/// no own `key` ([`typed_array::lacks_own`]: the subclass instance's `__dict__` field read in
/// place, else the payload's expando store), and, past a subclass's own prototypes, the kind
/// prototype's keys version and parent link. False when a check cannot be expressed; a guard
/// already emitted then only narrows the trace.
fn guard_member(
    rec: &mut Recorder,
    receiver: IrRef,
    object: Value,
    array: &JsTypedArray,
    key: Value,
    plan: &MemberPlan,
) -> RecResult<bool> {
    let rt = access::runtime_mut(rec);
    let kind_prototype = match plan.kind_prototype {
        Some((prototype, parent)) => match objects::dict::keys_version(rt, prototype) {
            0 => return Ok(false),
            keys => Some((prototype, parent, keys)),
        },
        None => None,
    };
    access::guard_shape(rec, receiver, object, plan.version)?;
    // VIEW_PROTOTYPE is set when metadata overrides the instance's prototype.
    guard_flags(rec, receiver, array.flags())?;
    if !guard_own_absent(rec, receiver, object, key)? {
        return Ok(false);
    }
    if let Some((prototype, parent, keys)) = kind_prototype {
        let value = prototype.value(access::runtime(rec));
        let proto = rec.kobj(value)?;
        access::guard_keys_version(rec, proto, Some(prototype), keys)?;
        let link = rec.emit(IrOp::FLOAD, IrType::VAL, proto.0, Field::DictPrototype as u16)?;
        let expected = rec.constant(parent)?;
        super::guard_identity(rec, link, expected)?;
    }
    Ok(true)
}

/// Proves an apply source still has the intrinsic length getter and the recorded live span.
pub(in crate::record) fn apply_items(
    rec: &mut Recorder,
    slot: usize,
    object: Value,
    count: usize,
    out: &mut [IrRef],
) -> RecResult<bool> {
    let array = buffers::typed_array(&object).expect("packed apply view");
    let kind = array.kind();
    let key = vm::js_runtime::apply::length_key(access::runtime(rec));
    let Some(plan) = typed_array::member_plan(access::runtime_mut(rec), object, key, false)
        .filter(|plan| plan.member == Member::Metadata)
    else {
        return Ok(false);
    };
    let recv = rec.get(slot)?;
    if !guard_member(rec, recv, object, array, key, &plan)? {
        return Ok(false);
    }
    let (base, len) = elements(rec, recv)?;
    let expected = rec.ki64(count as i64)?;
    rec.guard(IrOp::EQ, len, expected)?;
    for (i, operand) in out.iter_mut().enumerate() {
        *operand = if let Some(ty) = element_type(kind) {
            let at = if i == 0 { base } else {
                let offset = rec.ki64((i << kind.shift()) as i64)?;
                rec.emit(IrOp::ADD, IrType::PTR, base.0, offset.0)?
            };
            load(rec, kind, ty, at)?
        } else {
            let index = rec.kint(i as i64)?;
            helpers::call(rec, members::JS_TYPED_GET, &[recv, index])?
        };
    }
    Ok(true)
}

/// `%TypedArray%.prototype.at`: the indexed read after resolving a negative index against
/// the live view length. Out-of-bounds and detached views keep the method's own behavior.
pub(in crate::record) fn typed_array_at(
    rec: &mut Recorder,
    object: Value,
    receiver: IrRef,
    slot: Option<usize>,
) -> RecResult<Option<IrRef>> {
    let Some(array) = number_array(&object) else { return Ok(None) };
    let (kind, flags) = (array.kind(), array.flags());
    if rec.ty(receiver) != IrType::OBJ || !fixed_length(flags) { return Ok(None) }
    let Some(ty) = element_type(kind) else { return Ok(None) };
    let zero = rec.ki64(0)?;
    let (mut i, seen) = if let Some(s) = slot {
        let Some(result) = index(rec, Operand::reg(s))? else { return Ok(None) };
        result
    } else {
        (zero, 0)
    };
    if crate::record::access::position(seen, array.length()).is_none() { return Ok(None) }
    // `kind` is fixed by the guarded receiver class (or the rooted bound receiver).
    guard_flags(rec, receiver, flags)?;
    if seen < 0 {
        rec.guard(IrOp::LT, i, zero)?;
        let count = length(rec, receiver)?;
        i = rec.emit(IrOp::ADD, IrType::I64, count.0, i.0)?;
    }
    let at = element(rec, receiver, kind, i)?;
    load(rec, kind, ty, at).map(Some)
}

/// Proves `key` remains absent in the receiver's own property storage.
pub(super) fn guard_own_absent(rec: &mut Recorder, receiver: IrRef, object: Value, key: Value) -> RecResult<bool> {
    if access::runtime(rec).type_of(object).layout().has_dict() {
        return access::unshadowed_inline(rec, receiver, object, key);
    }
    let own = rec.emit(IrOp::FLOAD, IrType::VAL, receiver.0, Field::JsTaExpandos as u16)?;
    if typed_array::existing_expandos(access::runtime(rec), object).is_some() {
        let map = rec.emit(IrOp::UNBOX, IrType::DICT.guarded(), own.0, 0)?;
        let key = rec.kobj(key)?;
        let found = helpers::call(rec, helpers::DICT_LOOKUP, &[map, key])?;
        let missing = rec.kval(Value::MISSING)?;
        rec.guard(IrOp::EQ, found, missing)?;
    } else {
        let undefined = rec.kval(Value::UNDEFINED)?;
        rec.guard(IrOp::EQ, own, undefined)?;
    }
    Ok(true)
}

/// A typed array of any kind whose elements a trace can address: fixed-length and in bounds.
pub(super) fn addressable(object: &Value) -> Option<&JsTypedArray> {
    buffers::typed_array(object).filter(|array| fixed_length(array.flags()) && array.byte_span().is_some())
}

/// The first element and the element count of the [`addressable`] `array`'s view `receiver`,
/// whose class (fixing the kind) the caller guarded: its flags and live bounds are guarded,
/// leaving views that went out of bounds to the interpreter.
pub(super) fn view(rec: &mut Recorder, array: &JsTypedArray, receiver: IrRef) -> RecResult<(IrRef, IrRef)> {
    guard_flags(rec, receiver, array.flags())?;
    elements(rec, receiver)
}

/// `%TypedArray%.prototype.indexOf`/`lastIndexOf`/`includes` (`mode`) of the boxed `value`
/// from the widened integer `from`, on the guarded `receiver` of an [`addressable`] `object`:
/// the view's elements in IR, then a read-only scan (`js_typed_search`), the index or -1.
pub(in crate::record) fn typed_array_search(
    rec: &mut Recorder,
    object: Value,
    receiver: IrRef,
    value: IrRef,
    from: IrRef,
    mode: buffers::Search,
) -> RecResult<Option<IrRef>> {
    let Some(array) = addressable(&object) else { return Ok(None) };
    if rec.ty(receiver) != IrType::OBJ {
        return Ok(None);
    }
    let (first, count) = view(rec, array, receiver)?;
    let kind = rec.ki64(array.kind() as i64)?;
    let mode = rec.ki64(mode as i64)?;
    helpers::call(rec, members::JS_TYPED_SEARCH, &[first, count, value, from, kind, mode]).map(Some)
}

/// `Bun.indexOfLine(buffer, offset)` with the widened integer `offset`, for an
/// [`addressable`] typed array in `slot`: its class guarded and its bytes in IR, then
/// `memchr` (`js_index_of_line`), the index or -1. Other buffers keep the native.
pub(in crate::record) fn index_of_line(rec: &mut Recorder, slot: usize, offset: IrRef) -> RecResult<Option<IrRef>> {
    let object = rec.value(slot);
    let Some(array) = addressable(&object) else { return Ok(None) };
    let receiver = typed_receiver(rec, slot, object)?;
    let (first, count) = view(rec, array, receiver)?;
    let bytes = match array.kind().shift() {
        0 => count,
        shift => {
            let shift = rec.ki64(i64::from(shift))?;
            rec.emit(IrOp::BSHL, IrType::I64, count.0, shift.0)?
        }
    };
    helpers::call(rec, members::JS_INDEX_OF_LINE, &[first, bytes, offset]).map(Some)
}

/// Hashes a fixed view's guarded live byte span with an immediate seed.
pub(in crate::record) fn hash_view(rec: &mut Recorder, slot: usize, seed: IrRef) -> RecResult<Option<IrRef>> {
    let object = rec.value(slot);
    let Some(array) = addressable(&object) else { return Ok(None) };
    let receiver = typed_receiver(rec, slot, object)?;
    let (first, count) = view(rec, array, receiver)?;
    let cell = rec.emit(IrOp::FLOAD, IrType::PTR, receiver.0, Field::JsTaCell as u16)?;
    let bytes = match array.kind().shift() {
        0 => count,
        shift => {
            let shift = rec.ki64(i64::from(shift))?;
            rec.emit(IrOp::BSHL, IrType::I64, count.0, shift.0)?
        }
    };
    let digest = helpers::call(rec, helpers::natives::JS_HASH_BYTES, &[cell, first, bytes, seed])?;
    rec.emit(IrOp::USE, IrType::NIL, receiver.0, 0)?;
    Ok(Some(digest))
}

/// `R[A] = R[B][key]` for a typed array `object` and a Number key.
pub(super) fn get_elem(rec: &mut Recorder, slot: usize, object: Value, key: Operand) -> RecResult<IrRef> {
    let array = number_array(&object).ok_or(Abort("typed array receiver"))?;
    let (kind, flags, count) = (array.kind(), array.flags(), array.length());
    let receiver = typed_receiver(rec, slot, object)?;
    if fixed_length(flags)
        && let Some(ty) = element_type(kind)
        && let Some((index, recorded)) = index(rec, key)?
    {
        guard_flags(rec, receiver, flags)?;
        if let Ok(at) = usize::try_from(recorded)
            && at < count
        {
            let at = element(rec, receiver, kind, index)?;
            return load(rec, kind, ty, at);
        } else if count > 0 {
            // The view is in bounds, so its fixed count is the live one: any index at or past
            // it (negative ones included, unsigned) reads `undefined` whatever the buffer does.
            let count = length(rec, receiver)?;
            rec.guard(IrOp::UGE, index, count)?;
            return rec.kval(Value::UNDEFINED);
        }
    }
    let key = key.load(rec)?;
    helpers::call(rec, members::JS_TYPED_GET, &[receiver, key])
}

/// `R[B][key] = value` for a typed array `object`, a Number key and a callback-free primitive;
/// false (nothing recorded) for other stores.
pub(super) fn set_elem(
    rec: &mut Recorder,
    slot: usize,
    object: Value,
    key: Operand,
    value: Operand,
) -> RecResult<bool> {
    let Some(array) = number_array(&object) else {
        return Ok(false);
    };
    let seen = value.value(rec);
    if value.wide(rec) || array.is_readonly() || typed_array::number_no_callback(seen).is_none() {
        return Ok(false);
    }
    let (kind, flags, count) = (array.kind(), array.flags(), array.length());
    let receiver = typed_receiver(rec, slot, object)?;
    let native = seen.is_int() || (seen.is_float() && kind != ElemKind::U8Clamped);
    if flags == 0
        && native
        && let Some(ty) = element_type(kind)
        && let Some((index, recorded)) = index(rec, key)?
    {
        guard_flags(rec, receiver, flags)?;
        let item = value.load(rec)?;
        if usize::try_from(recorded).is_ok_and(|at| at < count) {
            let at = element(rec, receiver, kind, index)?;
            store(rec, kind, ty, at, item)?;
            return Ok(true);
        }
        if count > 0 {
            // A store past the fixed count of an in-bounds view converts a primitive (no
            // effect) and writes nothing.
            let count = length(rec, receiver)?;
            rec.guard(IrOp::UGE, index, count)?;
            return Ok(true);
        }
    }
    // A readonly view's stores raise: the flags guard keeps that view off this path.
    guard_flags(rec, receiver, flags)?;
    let key = key.load(rec)?;
    let item = if seen.is_undefined() {
        guard_type(rec, value, JsType::Undefined)?.ok_or(Abort("undefined store value"))?
    } else {
        value.load(rec)?
    };
    helpers::call(rec, members::JS_TYPED_SET, &[receiver, key, item])?;
    Ok(true)
}

/// A typed array's `length`, `byteLength` or `byteOffset` (of an exact instance or of a
/// subclass instance whose prototypes leave the shared getter visible); `None` for other
/// names.
pub(super) fn metadata(rec: &mut Recorder, slot: usize, object: Value, key: Value, name: &[u8]) -> RecResult<Option<IrRef>> {
    let Some(array) = buffers::typed_array(&object) else {
        return Ok(None);
    };
    let (kind, flags, count) = (array.kind(), array.flags(), array.length());
    if name != b"length" && name != b"byteLength" && name != b"byteOffset" {
        return Ok(None);
    }
    let Some(plan) = typed_array::member_plan(access::runtime_mut(rec), object, key, false)
        .filter(|plan| plan.member == Member::Metadata)
    else {
        return Ok(None);
    };
    let receiver = rec.get(slot)?;
    if !guard_member(rec, receiver, object, array, key, &plan)? {
        return Ok(None);
    }
    // A nonempty fixed-length view was in bounds at recording; others take the helper (an
    // empty or detached one is rare in a loop). `guard_member` guarded the flags.
    if !fixed_length(flags) || count == 0 {
        if name != b"length" {
            return Ok(None);
        }
        let len = helpers::call(rec, members::JS_TYPED_LEN, &[receiver])?;
        return i64_to_int(rec, len).map(Some);
    }
    guard_live(rec, receiver)?;
    let result = match name {
        b"length" => length(rec, receiver)?,
        b"byteOffset" => rec.emit(IrOp::FLOAD, IrType::I64, receiver.0, Field::JsTaByteOffset as u16)?,
        _ => {
            let count = length(rec, receiver)?;
            let shift = rec.ki64(i64::from(kind.shift()))?;
            rec.emit(IrOp::BSHL, IrType::I64, count.0, shift.0)?
        }
    };
    i64_to_int(rec, result).map(Some)
}
