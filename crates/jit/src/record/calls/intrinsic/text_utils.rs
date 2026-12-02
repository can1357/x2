//! Callback-free display and hash calls: coercions and observable options stay native.

use core::ops::Range;

use abi::Value;
use objects::dict::{self, Dict};
use objects::{Gc, Intrinsic, string::Str};
use vm::js_runtime;

use super::{Input, RecResult, Recorder, access, integer_or_omitted, runtime};
use crate::helpers::{self, natives};
use crate::ir::field::Field;
use crate::ir::{IrOp, IrRef, IrType};

/// Lower an already guarded Bun native target without invoking observable conversions.
pub(super) fn lower(rec: &mut Recorder, kind: Intrinsic, input: Input, args: Range<usize>) -> RecResult<Option<IrRef>> {
    match kind {
        Intrinsic::BunStripAnsi => strip(rec, input),
        Intrinsic::BunStringWidth => width(rec, input, args.into_iter().next()),
        Intrinsic::BunHash => hash(rec, input, args.into_iter().next()),
        _ => unreachable!(),
    }
}

fn strip(rec: &mut Recorder, input: Input) -> RecResult<Option<IrRef>> {
    let Some(text) = Gc::<Str>::exact(input.value(rec)) else { return Ok(None) };
    let source = input.get(rec)?;
    if rec.ty(source) != IrType::STR { return Ok(None) }
    if js_runtime::has_ansi(text) {
        return helpers::call(rec, natives::JS_STRIP_ANSI, &[source]).map(Some);
    }
    let escaped = helpers::call(rec, natives::JS_HAS_ANSI, &[source])?;
    let zero = rec.ki64(0)?;
    rec.guard(IrOp::EQ, escaped, zero)?;
    Ok(Some(source))
}

fn width(rec: &mut Recorder, input: Input, options: Option<usize>) -> RecResult<Option<IrRef>> {
    if !input.value(rec).is_str() { return Ok(None) }
    let literal = if let Some(slot) = options {
        let value = rec.value(slot);
        if value.is_undefined() {
            None
        } else {
            let Some(dict) = Gc::<Dict>::exact(value) else { return Ok(None) };
            if (dict.shape.get() == 0 && dict::len(dict) != 0) || !js_runtime::literal_width_options(runtime(rec), value) {
                return Ok(None);
            }
            Some((slot, dict))
        }
    } else {
        None
    };
    let text = input.get(rec)?;
    if rec.ty(text) != IrType::STR { return Ok(None) }
    let columns = if let Some((slot, dict)) = literal {
        let options = rec.get(slot)?;
        if rec.ty(options) != IrType::DICT || !access::guard_dict_keys(rec, options, dict)? {
            return Ok(None);
        }
        let options = access::value_ref(rec, slot)?;
        let columns = helpers::call(rec, natives::JS_STRING_WIDTH_OPTIONS, &[text, options])?;
        let zero = rec.ki64(0)?;
        rec.guard(IrOp::GE, columns, zero)?;
        columns
    } else {
        if let Some(slot) = options {
            let options = access::value_ref(rec, slot)?;
            let undefined = rec.kval(Value::UNDEFINED)?;
            rec.guard(IrOp::EQ, options, undefined)?;
        }
        helpers::call(rec, natives::JS_STRING_WIDTH, &[text])?
    };
    access::narrow(rec, columns).map(Some)
}

fn hash(rec: &mut Recorder, input: Input, seed: Option<usize>) -> RecResult<Option<IrRef>> {
    let Input::Slot(slot) = input else { return Ok(None) };
    let source = input.value(rec);
    let buffer = js_runtime::buffers::builtin_array_buffer(runtime(rec), &source).is_some_and(|b| !b.is_shared());
    if !buffer && !source.is_str() && js_runtime::buffers::typed_array(&source).is_none() {
        return Ok(None);
    }
    let seed = if let Some(arg) = seed.filter(|&s| rec.value(s).is_undefined()) {
        let value = access::value_ref(rec, arg)?;
        let undefined = rec.kval(Value::UNDEFINED)?;
        rec.guard(IrOp::EQ, value, undefined)?;
        rec.ki64(0)?
    } else {
        let Some(seed) = integer_or_omitted(rec, seed, 0)? else { return Ok(None) };
        seed
    };
    if source.is_str() {
        let text = input.get(rec)?;
        if rec.ty(text) != IrType::STR { return Ok(None) }
        return helpers::call(rec, natives::JS_HASH_STRING, &[text, seed]).map(Some);
    }
    if !buffer { return crate::record::js::hash_view(rec, slot, seed); }
    let receiver = input.get(rec)?;
    if rec.ty(receiver) != IrType::OBJ { return Ok(None); }
    access::guard_type_is(rec, receiver, runtime(rec).type_of(source))?;
    let cell = rec.emit(IrOp::FLOAD, IrType::PTR, receiver.0, Field::JsAbCell as u16)?;
    let len = rec.emit(IrOp::FLOAD, IrType::I64, cell.0, Field::BackingByteLen as u16)?;
    let data = rec.emit(IrOp::FLOAD, IrType::PTR, cell.0, Field::BackingData as u16)?;
    let digest = helpers::call(rec, natives::JS_HASH_BYTES, &[cell, data, len, seed])?;
    rec.emit(IrOp::USE, IrType::NIL, receiver.0, 0)?;
    Ok(Some(digest))
}
