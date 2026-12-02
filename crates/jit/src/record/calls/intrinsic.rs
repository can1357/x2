//! Guarded lowerings for native definitions shared by Python and JavaScript. Python bound
//! methods carry their receiver in the callable; unbound descriptors and JS prototypes
//! receive it in the call window. Static functions take their first explicit argument.

use core::ops::Range;

use abi::{CmpOp, Value};
use objects::descr::NativeEntry;
use objects::{Gc, Intrinsic, list};
use objects::list::List;

use super::{RecResult, Recorder, access, guard_target, runtime};
use crate::ir::{IrBuf, IrOp, IrRef, IrType};
use crate::record::arith::compare_guard;

mod base64;
mod bits;
mod bytes;
mod character;
mod atomics;
mod integer;
mod html;
mod substring;
mod text_utils;
mod text;

#[derive(Clone, Copy)]
enum Input {
    Slot(usize),
    Bound(Value),
}

impl Input {
    fn value(self, rec: &Recorder) -> Value {
        match self {
            Self::Slot(s) => rec.value(s),
            Self::Bound(v) => v,
        }
    }

    fn get(self, rec: &mut Recorder) -> RecResult<IrRef> {
        match self {
            Self::Slot(s) => rec.get(s),
            Self::Bound(v) => rec.constant(v),
        }
    }
}

/// Try the native's intrinsic before its typed or generic body. Each lowering must either
/// decline before effects or leave guards that prove the boxed body's result on this trace.
pub(super) fn record(
    rec: &mut Recorder,
    callee_slot: usize,
    callee: Value,
    entry: NativeEntry,
    kind: Intrinsic,
    mut args: Range<usize>,
) -> RecResult<Option<IrRef>> {
    use Intrinsic::*;
    type Lower = fn(&mut Recorder, Intrinsic, Input, Range<usize>) -> RecResult<Option<IrRef>>;
    let lower: Lower = match kind {
        PyStartsWith | PyEndsWith | PyFind | JsStartsWith | JsEndsWith | JsIndexOf => text::lower,
        IntIsInteger | FloatIsInteger | NumberIsInteger | NumberIsSafeInteger => integer::lower,
        ByteCharacter | StringAt => character::lower,
        AtomicsLoad | AtomicsStore | AtomicsAdd | AtomicsSub | AtomicsAnd | AtomicsOr | AtomicsXor | AtomicsExchange
        | AtomicsCompareExchange => atomics::lower,
        BitLength | BitCount => bits::lower,
        Atob | Btoa => base64::lower,
        EscapeHtml => html::lower,
        Substr => substring::lower,
        kind if crate::record::js::data_view_kind(kind).is_some() => data_view,
        StringRepeat => repeat,
        BunStripAnsi | BunStringWidth | BunHash => text_utils::lower,
        BufferIndex => buffer_index,
        ArrayAt | TypedArrayAt | IsArray => array,
        JsDefineResultIndex => define_result_index,
        JsAppendResult => append_result,
        CollectionForEachStep => collection_step,
        TypedArrayFill => typed_fill,
        TypedArraySet | TypedArrayCopyWithin | TypedArraySlice | TypedArraySubarray => typed_copy,
        TypedArrayIndexOf | TypedArrayLastIndexOf | TypedArrayIncludes => typed_search,
        IndexOfLine => index_of_line,
        ByteCompare | ByteCopy | ByteFillPattern | ByteIndexOf | ByteLastIndexOf
        | ByteUtf8Length | ByteUtf8CompleteLength | ByteEncodeInto | ByteEncodeUtf8
        | ByteEncodeUtf8Buffer | ByteEncodeLatin1 | ByteEncodeUtf16 | ByteDecodeBase64
        | ByteDecodeHex | ByteDecodeUtf8 | ByteDecodeLatin1 | ByteDecodeAscii
        | ByteDecodeWindows1252 | ByteDecodeUtf16Le | ByteDecodeUtf16Be
        | ByteEncodeBase64 | ByteEncodeHex | ByteIsView => bytes::lower,
        JsHasOwn | JsHasOwnProperty | JsObjectKeys | JsOwnKeys | JsOwnSymbols | JsOwnDescriptor => property,
        IsFinite | IsNan => float_predicate,
        _ => return Ok(None),
    };
    let (def, first, owner) = match entry {
        NativeEntry::Unbound { def, owner } => {
            let Some(slot) = args.next() else { return Ok(None) };
            let actual = runtime(rec).type_of(rec.value(slot));
            let typed = matches!(kind, TypedArrayAt | TypedArrayFill | TypedArrayIndexOf | TypedArrayLastIndexOf
                | TypedArrayIncludes | TypedArraySet | TypedArrayCopyWithin | TypedArraySlice | TypedArraySubarray);
            if actual != owner && !(typed && objects::descr::receiver_fits(actual, owner)) {
                return Ok(None);
            }
            (def, Input::Slot(slot), Some(actual))
        }
        NativeEntry::Bound { def, bound } => {
            let first = if matches!(kind, PyStartsWith | PyEndsWith | PyFind | BufferIndex | IntIsInteger | FloatIsInteger | BitLength | BitCount
                | TypedArrayAt | TypedArrayFill | TypedArrayIndexOf | TypedArrayLastIndexOf | TypedArrayIncludes
                | TypedArraySet | TypedArrayCopyWithin | TypedArraySlice | TypedArraySubarray)
                || crate::record::js::data_view_kind(kind).is_some()
            {
                Input::Bound(bound)
            } else if let Some(slot) = args.next() {
                Input::Slot(slot)
            } else if matches!(kind, NumberIsInteger | NumberIsSafeInteger | IsArray) {
                Input::Bound(Value::UNDEFINED)
            } else {
                return Ok(None);
            };
            (def, first, None)
        }
    };
    guard_target(rec, callee_slot, callee, def)?;
    if let Some(owner) = owner {
        let operand = first.get(rec)?;
        if rec.ty(operand) == IrType::OBJ {
            access::guard_type_is(rec, operand, owner)?;
        }
    }
    lower(rec, kind, first, args)
}

/// Intrinsics whose proof also accepts values unpacked by `apply`.
pub(super) fn packed(
    rec: &mut Recorder,
    def: &objects::MethodDef,
    args: &[super::apply::Argument],
) -> RecResult<Option<IrRef>> {
    if def.intrinsic == Some(Intrinsic::ByteCharacter)
        && let [arg] = *args
        && arg.0.is_int()
        && u8::try_from(arg.0.as_int()).is_ok()
    {
        let int = arg.typed(rec, IrType::INT)?;
        return character::byte_character(rec, int).map(Some);
    }
    Ok(None)
}

fn data_view(rec: &mut Recorder, kind: Intrinsic, first: Input, args: Range<usize>) -> RecResult<Option<IrRef>> {
    let receiver = first.get(rec)?;
    crate::record::js::data_view_access(rec, first.value(rec), receiver, kind, args)
}

/// Exact i32 array with immediate integer operands. A miss exits before the original
/// call, which raises; no trace keeps a transient address across an invalidating call.
fn buffer_index(rec: &mut Recorder, _: Intrinsic, first: Input, args: Range<usize>) -> RecResult<Option<IrRef>> {
    use crate::helpers::{self, natives};
    if !(1..=3).contains(&args.len()) || !args.clone().all(|s| rec.value(s).is_int_or_bool()) {
        return Ok(None);
    }
    let Some(provider) = helpers::buffer_provider(runtime(rec), first.value(rec)) else { return Ok(None) };
    let Some((b'i', count, data)) = helpers::buffer_word(runtime(rec), first.value(rec), 0) else {
        return Ok(None);
    };
    let arg = |n, default| args.clone().nth(n).map_or(default, |slot| rec.value(slot).as_int());
    // SAFETY: live, checked exact-format storage; observing the integer arguments cannot
    // resize the receiver. Don't record a path that already needs to raise.
    if unsafe { natives::buffer_index_i32(data.cast(), count as i64, arg(0, 0), arg(1, 0), arg(2, i64::MAX)) } < 0 {
        return Ok(None);
    }
    let zero = rec.ki64(0)?;
    let mut inputs = [zero; 3];
    let explicit_stop = args.len() == 3;
    for (slot, operand) in args.zip(&mut inputs) {
        let mut r = rec.get(slot)?;
        if rec.value(slot).is_bool() {
            r = crate::record::arith::to_int(rec, r)?;
        }
        if !matches!(rec.ty(r), IrType::INT | IrType::I64) { return Ok(None) }
        *operand = access::widen(rec, r)?;
    }
    let this = first.get(rec)?;
    let query = access::buffer_query(rec, b'i', provider)?;
    let (base, len) = access::buffer_layout(rec, this, query)?;
    let [needle, start, stop] = inputs;
    let stop = if explicit_stop { stop } else { len };
    let index = helpers::call(rec, natives::BUFFER_INDEX_I32, &[base, len, needle, start, stop])?;
    // As for subscriptions, the owner roots storage the layout may have read earlier.
    rec.emit(IrOp::USE, IrType::NIL, this.0, 0)?;
    rec.guard(IrOp::GE, index, zero)?;
    access::narrow(rec, index).map(Some)
}

fn property(rec: &mut Recorder, kind: Intrinsic, first: Input, args: Range<usize>) -> RecResult<Option<IrRef>> {
    let Input::Slot(slot) = first else { return Ok(None) };
    crate::record::js::own_property(rec, kind, slot, args.into_iter().next())
}

fn repeat(rec: &mut Recorder, _: Intrinsic, first: Input, mut args: Range<usize>) -> RecResult<Option<IrRef>> {
    let Some(slot) = args.next() else { return Ok(None) };
    let count = rec.value(slot);
    if !first.value(rec).is_str() || !count.is_int() || count.as_int() < 0 {
        return Ok(None);
    }
    let text = first.get(rec)?;
    let n = rec.get(slot)?;
    if rec.ty(text) != IrType::STR || rec.ty(n) != IrType::INT {
        return Ok(None);
    }
    let zero = rec.kint(0)?;
    rec.guard(IrOp::GE, n, zero)?;
    let count = access::widen(rec, n)?;
    crate::helpers::call(rec, crate::helpers::natives::JS_REPEAT, &[text, count]).map(Some)
}

fn float_predicate(rec: &mut Recorder, kind: Intrinsic, first: Input, args: Range<usize>) -> RecResult<Option<IrRef>> {
    let value = first.value(rec);
    if !args.is_empty() || !super::is_number(value) { return Ok(None) }
    let finite = kind == Intrinsic::IsFinite;
    let x = first.get(rec)?;
    match rec.ty(x) {
        IrType::INT => return Ok(Some(IrBuf::kbool(finite))),
        IrType::FLT => {}
        _ => return Ok(None),
    }
    let (op, left, right, holds) = if finite {
        let magnitude = rec.emit(IrOp::ABS, IrType::FLT, x.0, 0)?;
        (CmpOp::Lt, magnitude, rec.kflt(f64::INFINITY)?, value.is_int() || value.as_f64().is_finite())
    } else {
        (CmpOp::Ne, x, x, value.is_float() && value.as_f64().is_nan())
    };
    rec.guard(compare_guard(op, true, holds), left, right)?;
    Ok(Some(IrBuf::kbool(holds)))
}

fn typed_fill(rec: &mut Recorder, _: Intrinsic, first: Input, args: Range<usize>) -> RecResult<Option<IrRef>> {
    use crate::helpers::{self, members::JS_TYPED_FILL};
    let seen = first.value(rec);
    let Some(array) = vm::js_runtime::buffers::typed_array(&seen) else { return Ok(None) };
    if array.kind().is_bigint() || array.is_readonly() || args.is_empty()
        || !args.clone().take(3).all(|slot| rec.value(slot).is_int())
    {
        return Ok(None);
    }
    let this = first.get(rec)?;
    let mut inputs = [this; 3];
    for (i, input) in inputs.iter_mut().enumerate() {
        let slot = args.start + i;
        *input = if slot < args.end {
            let r = rec.get(slot)?;
            if rec.ty(r) != IrType::INT { return Ok(None) }
            access::widen(rec, r)?
        } else {
            rec.ki64(if i == 1 { 0 } else { i64::MAX })?
        };
    }
    let [value, start, end] = inputs;
    let result = helpers::call(rec, JS_TYPED_FILL, &[this, value, start, end])?;
    rec.guard_accepted(result)?;
    Ok(Some(this))
}

fn typed_copy(rec: &mut Recorder, kind: Intrinsic, first: Input, args: Range<usize>) -> RecResult<Option<IrRef>> {
    let receiver = first.get(rec)?;
    crate::record::js::lower_typed_copy(rec, kind, first.value(rec), receiver, args)
}

/// An integer fromIndex, or the omitted one (`lastIndexOf`'s is `i64::MAX`, the last
/// element), widened; `None` for another operand, which a coercion may observe.
fn integer_or_omitted(rec: &mut Recorder, slot: Option<usize>, omitted: i64) -> RecResult<Option<IrRef>> {
    let Some(slot) = slot else { return rec.ki64(omitted).map(Some) };
    if !rec.value(slot).is_int() {
        return Ok(None);
    }
    let r = rec.get(slot)?;
    if rec.ty(r) != IrType::INT {
        return Ok(None);
    }
    access::widen(rec, r).map(Some)
}

/// `indexOf`, `lastIndexOf` or `includes` of a typed array of a guarded class with any search
/// value (compared without coercion) and an integer or omitted fromIndex.
fn typed_search(rec: &mut Recorder, kind: Intrinsic, first: Input, args: Range<usize>) -> RecResult<Option<IrRef>> {
    use vm::js_runtime::buffers::Search;
    let mode = match kind {
        Intrinsic::TypedArrayIncludes => Search::Includes,
        Intrinsic::TypedArrayIndexOf => Search::IndexOf,
        _ => Search::LastIndexOf,
    };
    if !(1..=2).contains(&args.len()) {
        return Ok(None);
    }
    let omitted = if mode == Search::LastIndexOf { i64::MAX } else { 0 };
    let Some(from) = integer_or_omitted(rec, args.clone().nth(1), omitted)? else { return Ok(None) };
    let value = access::value_ref(rec, args.start)?;
    let receiver = first.get(rec)?;
    let Some(index) = crate::record::js::typed_array_search(rec, first.value(rec), receiver, value, from, mode)? else {
        return Ok(None);
    };
    if mode == Search::Includes {
        let zero = rec.ki64(0)?;
        return rec.emit(IrOp::CMPLE, IrType::BOOL, zero.0, index.0).map(Some);
    }
    access::narrow(rec, index).map(Some)
}

/// `Bun.indexOfLine(buffer, offset?)` with an integer or omitted offset on a typed array.
fn index_of_line(rec: &mut Recorder, _: Intrinsic, first: Input, mut args: Range<usize>) -> RecResult<Option<IrRef>> {
    let Input::Slot(slot) = first else { return Ok(None) };
    if args.len() > 1 {
        return Ok(None);
    }
    let Some(offset) = integer_or_omitted(rec, args.next(), 0)? else { return Ok(None) };
    let Some(index) = crate::record::js::index_of_line(rec, slot, offset)? else { return Ok(None) };
    access::narrow(rec, index).map(Some)
}

/// A filter traverses many inputs into one dense result. Record its amortized
/// fast path even when the recording iteration happens to grow the backing.
/// Both executions append exactly once; the capacity guard precedes the store
/// and resumes at the writer call, *after* the guest predicate. A side trace
/// starting there on a full result takes the real, allocating native.
fn append_result(rec: &mut Recorder, _: Intrinsic, first: Input, args: Range<usize>) -> RecResult<Option<IrRef>> {
    let Some(list) = Gc::<List>::exact(first.value(rec)) else { return Ok(None); };
    // A full result grows through the native writer, as the interpreter grows it, so the
    // capacities the trace meets are the ones it recorded.
    if args.len() != 1 || list::len(list) == list::capacity(list) {
        return Ok(None);
    }
    let items = first.get(rec)?;
    if rec.ty(items) != IrType::LIST { return Ok(None); }
    let item = access::value_ref(rec, args.start)?;
    access::append_with_room(rec, items, item)?;
    rec.kval(Value::UNDEFINED).map(Some)
}

/// The `Map`/`Set` `forEach` kernel's cursor step (`step(cursor, pair)`) in IR: the private
/// iterator's step ([`crate::record::table_iter::take`]) writing the entry into the private
/// two-item pair, `true`; at the end `false`, the iterator done as the native step leaves it.
fn collection_step(rec: &mut Recorder, _: Intrinsic, first: Input, args: Range<usize>) -> RecResult<Option<IrRef>> {
    use crate::record::table_iter;
    use vm::js_runtime::{IteratorPick, JsLeaf};
    let Input::Slot(cursor_slot) = first else { return Ok(None) };
    if args.len() != 1 { return Ok(None) }
    let pair_slot = args.start;
    let Some((class, IteratorPick::Entries, step)) = JsLeaf::iterator_step(runtime(rec), first.value(rec)) else {
        return Ok(None);
    };
    if !Gc::<List>::exact(rec.value(pair_slot)).is_some_and(|pair| list::len(pair) == 2) {
        return Ok(None);
    }
    let pair = rec.get(pair_slot)?;
    if rec.ty(pair) != IrType::LIST { return Ok(None) }
    let Some(it) = access::heap_ref(rec, cursor_slot)? else { return Ok(None) };
    table_iter::guard_class(rec, it, class)?;
    access::guard_dense_list(rec, pair)?;
    let length = rec.emit(IrOp::FLOAD, IrType::I64, pair.0, crate::ir::Field::ListLen as u16)?;
    let two = rec.ki64(2)?;
    rec.guard(IrOp::EQ, length, two)?;
    let Some(taken) = table_iter::take(rec, it, step, true)? else {
        return rec.kval(Value::FALSE).map(Some);
    };
    let items = rec.emit(IrOp::FLOAD, IrType::PTR, pair.0, crate::ir::Field::ListItems as u16)?;
    for (index, word) in (0_i64..).zip([taken.key, taken.value.expect("values loaded")]) {
        let index = rec.ki64(index)?;
        let at = access::aref(rec, items, index)?;
        rec.emit(IrOp::ASTORE, IrType::NIL, at.0, word.0)?;
        access::item_barrier(rec, pair, index, word)?;
    }
    taken.commit(rec)?;
    rec.kval(Value::TRUE).map(Some)
}

/// A window body's fresh result with room for its source's length (`newResult(n)`): `NEWLIST
/// n` emptied, the empty list with `n` inline slots that `list::with_capacity` makes, which
/// the sink pass may remove. The count is guarded: an allocation's item count is a constant,
/// and the unrolled window runs this length anyway.
pub(super) fn new_result(
    rec: &mut Recorder, callee_slot: usize, callee: Value, def: &objects::MethodDef, args: Range<usize>,
) -> RecResult<Option<IrRef>> {
    if args.len() != 1 { return Ok(None); }
    let count = rec.value(args.start);
    if !count.is_int() || !(0..=vm::js_runtime::WINDOW_MAX as i64).contains(&count.as_int()) {
        return Ok(None);
    }
    let length = rec.get(args.start)?;
    if rec.ty(length) != IrType::INT { return Ok(None); }
    guard_target(rec, callee_slot, callee, def)?;
    let expected = rec.constant(count)?;
    rec.guard(IrOp::EQ, length, expected)?;
    let list = rec.emit(IrOp::NEWLIST, IrType::LIST.guarded(), count.as_int() as u16, 0)?;
    let empty = rec.ki64(0)?;
    access::set_list_len(rec, list, empty)?;
    Ok(Some(list))
}

/// Copy a small packed mapper result without allocating a temporary Array when
/// its producer is inlined. Guard the live shape and finish the full append or
/// exit at the writer call; fallback must not replay the mapper or a prefix.
pub(super) fn flatten_result(
    rec: &mut Recorder, callee_slot: usize, callee: Value, def: &objects::MethodDef, args: Range<usize>,
) -> RecResult<Option<IrRef>> {
    const MAX_UNROLL: usize = 4;
    if args.len() != 2 { return Ok(None); }
    let Some(out) = Gc::<List>::exact(rec.value(args.start)) else { return Ok(None); };
    let Some(mapped) = Gc::<List>::exact(rec.value(args.start + 1)) else { return Ok(None); };
    let count = list::len(mapped);
    if count > MAX_UNROLL || list::has_holes(mapped)
        || (rec.side && rec.count == 1 && list::capacity(out) - list::len(out) < count)
    {
        return Ok(None);
    }
    let target = rec.get(args.start)?;
    let source = rec.get(args.start + 1)?;
    if rec.ty(target) != IrType::LIST || rec.ty(source) != IrType::LIST { return Ok(None); }
    guard_target(rec, callee_slot, callee, def)?;
    access::guard_dense_elements(rec, source)?;
    let length = rec.emit(IrOp::FLOAD, IrType::I64, source.0, crate::ir::Field::ListLen as u16)?;
    let expected = rec.ki64(count as i64)?;
    rec.guard(IrOp::EQ, length, expected)?;
    if count != 0 {
        let data = rec.emit(IrOp::FLOAD, IrType::PTR, source.0, crate::ir::Field::ListItems as u16)?;
        let mut values = [IrRef::NONE; MAX_UNROLL];
        for (index, value) in values[..count].iter_mut().enumerate() {
            let index = rec.ki64(index as i64)?;
            let address = access::aref(rec, data, index)?;
            *value = rec.emit(IrOp::ALOAD, IrType::VAL, address.0, 0)?;
        }
        access::append_many_with_room(rec, target, &values[..count])?;
    }
    rec.kval(Value::UNDEFINED).map(Some)
}

/// `put(out, i, value)` of the private map kernel. On the dense path `i`
/// is the next result slot, so this is an ordinary traceable append, not a
/// native call clobbering the callback's loop invariants. A gap (a deleted or
/// inherited source index), a sparse write or another index uses the full
/// `define` leaf. The callback has already returned and is never replayed.
fn define_result_index(rec: &mut Recorder, _: Intrinsic, first: Input, args: Range<usize>) -> RecResult<Option<IrRef>> {
    if args.len() != 2 { return Ok(None); }
    let out = first.value(rec);
    let Some(list) = Gc::<List>::exact(out) else { return Ok(None) };
    let key = rec.value(args.start);
    if !key.is_int() || key.as_int() as u64 >= u64::from(u32::MAX)
        || key.as_int() as usize != list::len(list) { return Ok(None); }
    let items = first.get(rec)?;
    let key = rec.get(args.start)?;
    if rec.ty(items) != IrType::LIST || rec.ty(key) != IrType::INT { return Ok(None); }
    let index = access::widen(rec, key)?;
    let max = rec.ki64(i64::from(u32::MAX))?;
    rec.guard(IrOp::ULT, index, max)?;
    let len = rec.emit(IrOp::FLOAD, IrType::I64, items.0, crate::ir::Field::ListLen as u16)?;
    rec.guard(IrOp::EQ, index, len)?;
    let value = access::value_ref(rec, args.start + 1)?;
    access::append(rec, out, items, value)?;
    rec.kval(Value::UNDEFINED).map(Some)
}

fn array(rec: &mut Recorder, kind: Intrinsic, first: Input, args: Range<usize>) -> RecResult<Option<IrRef>> {
    let value = first.value(rec);
    if kind == Intrinsic::IsArray {
        // OBJ includes proxies (revocation can throw), list subclasses, and `arguments`.
        // Only exact list tags denote arrays unconditionally.
        if value.is_obj() { return Ok(None) }
        let x = first.get(rec)?;
        if rec.ty(x) == IrType::VAL {
            if !value.is_undefined() { return Ok(None) }
            let undefined = rec.kval(Value::UNDEFINED)?;
            rec.guard(IrOp::EQ, x, undefined)?;
        }
        return Ok(Some(IrBuf::kbool(rec.ty(x) == IrType::LIST)));
    }
    if kind == Intrinsic::TypedArrayAt {
        let receiver = first.get(rec)?;
        return crate::record::js::typed_array_at(rec, value, receiver, args.into_iter().next());
    }
    let Some(list) = Gc::<List>::exact(value) else { return Ok(None) };
    let index = if let Some(slot) = args.into_iter().next() {
        let v = rec.value(slot);
        if !v.is_int() { return Ok(None) }
        let i = rec.get(slot)?;
        if rec.ty(i) != IrType::INT { return Ok(None) }
        (access::Key::Slot { key: i, negative: v.as_int() < 0 }, v.as_int())
    } else {
        (access::Key::Const(0), 0)
    };
    let len = list::len(list);
    let in_range = access::position(index.1, len).is_some();
    // Past either end reads no element (a hole there is no concern): `undefined`.
    if in_range && list::has_holes(list) { return Ok(None) }
    let items = first.get(rec)?;
    if rec.ty(items) != IrType::LIST { return Ok(None) }
    if !in_range {
        access::list_index_misses(rec, items, index.0)?;
        return rec.kval(Value::UNDEFINED).map(Some);
    }
    access::dense_list_item(rec, items, index.0, len).map(Some)
}
