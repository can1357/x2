//! Common Latin-1 fast paths. Code-point and UTF-16 indices agree for these strings;
//! Python slice bounds and JS positions intentionally do not agree.

use core::ops::Range;

use abi::Value;
use objects::string::{self, Str};
use objects::{Gc, Intrinsic};

use super::{Input, RecResult, Recorder};
use crate::helpers::{self, natives};
use crate::ir::ops::{XLOAD_READONLY, conv_mode};
use crate::ir::{Field, IrBuf, IrOp, IrRef, IrType};
use crate::record::{access, calls::guard_identity};

fn latin1(value: Value) -> Option<Gc<Str>> {
    Gc::<Str>::exact(value).filter(|s| string::unit_width(*s) == 1)
}

fn raw(rec: &mut Recorder, value: IrRef, ty: IrType) -> RecResult<IrRef> {
    rec.emit(IrOp::CONV, IrType::I64, value.0, conv_mode(ty, IrType::I64))
}

/// The STR tag proves the exact type; the state guard proves one byte per unit and the
/// observed storage kind (`inline`, else out of line: [`access::str_units`]).
fn guard_latin1(rec: &mut Recorder, s: IrRef, inline: bool) -> RecResult<()> {
    let state = rec.emit(IrOp::FLOAD, IrType::U32, s.0, Field::StrState as u16)?;
    let state = raw(rec, state, IrType::U32)?;
    let mask = rec.ki64(i64::from(Str::PREFIX_FLAG | 6))?;
    let state = rec.emit(IrOp::BAND, IrType::I64, state.0, mask.0)?;
    let expected = rec.ki64(access::storage_bits(inline))?;
    rec.guard(IrOp::EQ, state, expected)
}

/// The code-point count is also the UTF-16 length, including for append-buffer
/// prefixes: no payload is addressed by this proof.
pub(super) fn bmp_len(rec: &mut Recorder, s: IrRef) -> RecResult<IrRef> {
    let state = rec.emit(IrOp::FLOAD, IrType::U32, s.0, Field::StrState as u16)?;
    let state = raw(rec, state, IrType::U32)?;
    let four = rec.ki64(4)?;
    let astral = rec.emit(IrOp::BAND, IrType::I64, state.0, four.0)?;
    let zero = rec.ki64(0)?;
    rec.guard(IrOp::EQ, astral, zero)?;
    rec.emit(IrOp::FLOAD, IrType::I64, s.0, Field::StrLength as u16)
}

#[derive(Clone, Copy)]
struct Bound {
    ir: IrRef,
    value: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Position {
    PythonStart,
    PythonStop,
    Js,
}

/// Python does not clamp a start past the end; even an empty affix then fails to match.
fn bound(rec: &mut Recorder, slot: usize, len: Bound, position: Position) -> RecResult<Bound> {
    let mut value = rec.value(slot).as_int();
    let arg = rec.get(slot)?;
    let mut ir = access::widen(rec, arg)?;
    let zero = rec.ki64(0)?;
    if position == Position::Js {
        ir = rec.emit(IrOp::MAX, IrType::I64, ir.0, zero.0)?;
        value = value.max(0);
    } else if value < 0 {
        rec.guard(IrOp::LT, ir, zero)?;
        ir = rec.emit(IrOp::ADD, IrType::I64, ir.0, len.ir.0)?;
        ir = rec.emit(IrOp::MAX, IrType::I64, ir.0, zero.0)?;
        value = (value + len.value).max(0);
    } else {
        rec.guard(IrOp::GE, ir, zero)?;
    }
    if position != Position::PythonStart {
        ir = rec.emit(IrOp::MIN, IrType::I64, ir.0, len.ir.0)?;
        value = value.min(len.value);
    }
    Ok(Bound { ir, value })
}

pub(super) fn lower(
    rec: &mut Recorder,
    kind: Intrinsic,
    first: Input,
    mut args: Range<usize>,
) -> RecResult<Option<IrRef>> {
    use Intrinsic::*;
    let js = matches!(kind, JsStartsWith | JsEndsWith | JsIndexOf);
    let suffix = matches!(kind, PyEndsWith | JsEndsWith);
    let find = matches!(kind, PyFind | JsIndexOf);
    let Some(arg) = args.next() else { return Ok(None) };
    let max_bounds = if js { 1 } else { 2 };
    if args.len() > max_bounds || !args.clone().all(|s| rec.value(s).is_int()) {
        return Ok(None);
    }
    let pattern = rec.value(arg);
    if kind == JsIndexOf && first.value(rec).is_str() && pattern.is_str() {
        let needle = rec.get(arg)?;
        // A variable needle isn't a character just because it was one during
        // recording. The Latin-1 character table proves width one for every hit.
        if (!needle.is_const() && crate::opt::mem::table_char(rec.ir(), needle).is_none())
            || latin1(pattern).is_none_or(|p| string::len(p) != 1)
            || latin1(first.value(rec)).is_none()
        {
            let text = first.get(rec)?;
            let text = access::slice_typed(rec, text, IrType::STR)?;
            let needle = access::slice_typed(rec, needle, IrType::STR)?;
            if args.is_empty()
                && let Some(src) = Gc::<Str>::exact(first.value(rec))
                && let Some(pat) = Gc::<Str>::exact(pattern)
                && string::unit_width(src) <= 2 && string::len(pat) > string::len(src)
            {
                // Every needle has at least one UTF-16 unit per stored code point.
                // Its width and representation need no guards, nor does its identity.
                let available = bmp_len(rec, text)?;
                let needed = rec.emit(IrOp::FLOAD, IrType::I64, needle.0, Field::StrLength as u16)?;
                rec.guard(IrOp::GT, needed, available)?;
                return rec.kint(-1).map(Some);
            }
            let pos = if let Some(slot) = args.next() {
                let arg = rec.get(slot)?;
                access::widen(rec, arg)?
            } else { rec.ki64(0)? };
            let index = helpers::call(rec, natives::JS_STR_INDEX_OF, &[text, needle, pos])?;
            return access::narrow(rec, index).map(Some);
        }
    }
    if js && !find && args.len() == 1 && first.value(rec).is_str() && pattern.is_str() {
        let pattern_ref = rec.get(arg)?;
        // Keep inline short-constant compares on Latin-1. Dynamic affixes
        // or wide strings with an integer position need no JS coercion,
        // RegExp hook lookup or receiver-call trampoline.
        if !pattern_ref.is_const() || latin1(first.value(rec)).is_none()
            || latin1(pattern).is_none_or(|s| string::len(s) > 8)
        {
            let source = first.get(rec)?;
            let source = access::slice_typed(rec, source, IrType::STR)?;
            let needle = access::slice_typed(rec, pattern_ref, IrType::STR)?;
            let pos = rec.get(args.start)?;
            if rec.ty(pos).base() != IrType::INT { return Ok(None); }
            let pos = access::widen(rec, pos)?;
            let suffix = rec.ki64(i64::from(suffix))?;
            return helpers::call(rec, natives::JS_STR_AFFIX_AT, &[source, needle, pos, suffix]).map(Some);
        }
    }
    if js && !find && args.is_empty() && first.value(rec).is_str() && pattern.is_str() {
        // Only a constant short Latin-1 affix is compared inline; a needle the trace computes
        // (a fresh prefix per outer iteration) would fail the identity guard below.
        let pattern_ref = rec.get(arg)?;
        let inline = pattern_ref.is_const()
            && latin1(first.value(rec)).is_some()
            && latin1(pattern).is_some_and(|needle| string::len(needle) <= 8);
        if !inline {
            let source = first.get(rec)?;
            let source = access::slice_typed(rec, source, IrType::STR)?;
            let needle = access::slice_typed(rec, pattern_ref, IrType::STR)?;
            if !suffix
                && let Some(src) = latin1(first.value(rec))
                && let Some(pat) = latin1(pattern)
                && let (Some(&a), Some(&b)) = (string::narrow_units(&src).and_then(|s| s.first()),
                                               string::narrow_units(&pat).and_then(|s| s.first()))
                && a != b
            {
                // A mismatch of the first UTF-16 units decides startsWith, even
                // for two changing strings. Don't guard the identities or lengths.
                // Out-of-line units keep a copy of their first byte at `StrData` too.
                let first_byte = |rec: &mut Recorder, text: IrRef, inline: bool| -> RecResult<IrRef> {
                    guard_latin1(rec, text, inline)?;
                    let n = rec.emit(IrOp::FLOAD, IrType::I64, text.0, Field::StrLength as u16)?;
                    let zero = rec.ki64(0)?;
                    rec.guard(IrOp::GT, n, zero)?;
                    rec.emit(IrOp::FLOAD, IrType::U8, text.0, Field::StrData as u16)
                };
                let a = first_byte(rec, source, src.has_inline_units())?;
                let b = first_byte(rec, needle, pat.has_inline_units())?;
                rec.guard(IrOp::NE, a, b)?;
                return Ok(Some(IrBuf::kbool(false)));
            }
            let suffix = rec.ki64(i64::from(suffix))?;
            return helpers::call(rec, natives::JS_STR_AFFIX, &[source, needle, suffix]).map(Some);
        }
    }
    let Some(text) = latin1(first.value(rec)) else { return Ok(None) };
    let Some(needle) = latin1(pattern) else { return Ok(None) };
    let size = string::len(needle);
    if (find && size != 1) || size > 8 {
        return Ok(None);
    }

    let source = first.get(rec)?;
    let pattern_ref = rec.get(arg)?;
    let inline = text.has_inline_units();
    guard_latin1(rec, source, inline)?;
    let zero = Bound { ir: rec.ki64(0)?, value: 0 };
    let len = Bound {
        ir: rec.emit(IrOp::FLOAD, IrType::I64, source.0, Field::StrLength as u16)?,
        value: string::len(text) as i64,
    };
    let (mut start, mut end) = (zero, len);
    if let Some(pos) = args.next() {
        // A JS endsWith position is an end; both Python predicates take a start first.
        let pos = bound(rec, pos, len, if js { Position::Js } else { Position::PythonStart })?;
        if js && suffix { end = pos; } else { start = pos; }
    }
    if let Some(stop) = args.next() {
        end = bound(rec, stop, len, Position::PythonStop)?;
    }
    if find {
        // The character itself need not be constant: extract its unit every iteration.
        let unit = if let Some(unit) = crate::opt::mem::table_char(rec.ir(), pattern_ref) {
            unit
        } else {
            guard_latin1(rec, pattern_ref, needle.has_inline_units())?;
            let n = rec.emit(IrOp::FLOAD, IrType::I64, pattern_ref.0, Field::StrLength as u16)?;
            let one = rec.ki64(1)?;
            rec.guard(IrOp::EQ, n, one)?;
            let unit = rec.emit(IrOp::FLOAD, IrType::U8, pattern_ref.0, Field::StrData as u16)?;
            raw(rec, unit, IrType::U8)?
        };
        let index = helpers::call(rec, natives::LATIN1_FIND_BYTE, &[source, unit, start.ir, end.ir])?;
        return access::narrow(rec, index).map(Some);
    }

    // Embed the short affix's bytes only behind its (rooted) identity. A dynamic source is
    // never pinned to the observed object; all bounds, loads and comparisons use its ref.
    guard_identity(rec, pattern_ref, pattern)?;
    let available = rec.emit(IrOp::SUB, IrType::I64, end.ir.0, start.ir.0)?;
    let width = rec.ki64(size as i64)?;
    if end.value - start.value < size as i64 {
        rec.guard(IrOp::LT, available, width)?;
        return Ok(Some(IrBuf::kbool(false)));
    }
    rec.guard(IrOp::GE, available, width)?;
    if size == 0 {
        return Ok(Some(IrBuf::kbool(true)));
    }
    let offset = if suffix {
        rec.emit(IrOp::SUB, IrType::I64, end.ir.0, width.0)?
    } else {
        start.ir
    };
    let data = access::str_units(rec, source, inline)?;
    let address = rec.emit(IrOp::ADD, IrType::PTR, data.0, offset.0)?;
    let expected = string::narrow_units(&needle).expect("checked Latin-1 affix");
    // At most two native-word loads; the last may overlap the first but never overreads.
    let word = 1 << size.ilog2();
    let mut difference = word_diff(rec, address, &expected[..word])?;
    if size != word {
        let tail = rec.ki64((size - word) as i64)?;
        let address = rec.emit(IrOp::ADD, IrType::PTR, address.0, tail.0)?;
        let last = word_diff(rec, address, &expected[size - word..])?;
        difference = rec.emit(IrOp::BOR, IrType::I64, difference.0, last.0)?;
    }
    let at = if suffix { end.value as usize - size } else { start.value as usize };
    let bytes = string::narrow_units(&text).expect("checked Latin-1 receiver");
    let equal = &bytes[at..at + size] == expected;
    rec.guard(if equal { IrOp::EQ } else { IrOp::NE }, difference, zero.ir)?;
    Ok(Some(IrBuf::kbool(equal)))
}

fn word_diff(rec: &mut Recorder, address: IrRef, bytes: &[u8]) -> RecResult<IrRef> {
    let (ty, expected) = match *bytes {
        [a] => (IrType::U8, i64::from(a)),
        [a, b] => (IrType::U16, i64::from(u16::from_ne_bytes([a, b]))),
        [a, b, c, d] => (IrType::U32, i64::from(u32::from_ne_bytes([a, b, c, d]))),
        [a, b, c, d, e, f, g, h] => (IrType::I64, i64::from_ne_bytes([a, b, c, d, e, f, g, h])),
        _ => unreachable!("non-word affix chunk"),
    };
    let flags = XLOAD_READONLY | bytes.len().ilog2() as u16;
    let value = rec.emit(IrOp::XLOAD, ty, address.0, flags)?;
    let value = if ty == IrType::I64 { value } else { raw(rec, value, ty)? };
    let constant = rec.ki64(expected)?;
    rec.emit(IrOp::BXOR, IrType::I64, value.0, constant.0)
}
