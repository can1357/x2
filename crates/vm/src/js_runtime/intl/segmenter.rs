//! `Intl.Segmenter` (JSC's `IntlSegmenter`, `IntlSegments` and `IntlSegmentIterator`):
//! `UBreakIterator`s of the requested granularity, cloned onto the UTF-16 text of each
//! `segment()` call, and the boundary walks JSC makes on them. Boundaries come back as
//! `[start, end, ruleStatus]` in UTF-16 indices; the JS side slices the input and derives
//! `isWordLike` from the rule status for word granularity.

use std::rc::Rc;

use abi::Value;
use objects::native::NativeObject;
use objects::{MethodDef, PyResult, Rt, SigEffects};

use super::{alloc, arg, c_string, int, ints, natives, object, payload, text, wrap};

/// Natives that move a break iterator's position.
const MOVES: SigEffects = SigEffects::READS.union(SigEffects::WRITES).union(SigEffects::ALLOCATES).union(SigEffects::THROWS);

pub(super) static FUNCTIONS: &[MethodDef] = natives! {
    "segmenterOpen" => open(kind, locale);
    "segmentsCreate" => segments_create(segmenter, input);
    "segmentsContaining" => segments_containing(segments, index): MOVES;
    "segmentIteratorCreate" => iterator_create(segments);
    "segmentIteratorNext" => iterator_next(iterator): MOVES;
};

/// A break iterator walking a text ICU does not copy, kept alive here.
struct Breaker {
    /// The iterator (declared first: closed before the text it points into is freed).
    iterator: icu::Owned<icu::UBreakIterator>,
    /// The UTF-16 text, shared by a `Segments` object and its iterators.
    text: Rc<[u16]>,
}

// SAFETY: the payload holds no GC references; dropping it closes the iterator and frees the
// text, which runs no guest code and allocates nothing on the GC heap.
unsafe impl NativeObject for Breaker {
    fn external_bytes(&self) -> usize {
        self.text.len() * 2
    }
}

/// `segmenterOpen(kind, locale)`: `ubrk_open(kind, locale, nullptr, 0)` with `kind`
/// `UBRK_CHARACTER`, `UBRK_WORD` or `UBRK_SENTENCE`; `undefined` when ICU fails.
fn open(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let kind = int(rt, arg(args, 0))?;
    let locale = c_string(rt, arg(args, 1))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: NUL-terminated locale; no text yet; ICU writes the status.
    let pointer = unsafe { icu::ubrk_open(kind, locale.as_ptr(), core::ptr::null(), 0, &raw mut status) };
    // SAFETY: ICU hands over a fresh iterator (or null); `Owned` closes it on failure.
    let owned = unsafe { icu::Owned::new(pointer, icu::ubrk_close) };
    if icu::failure(status) || owned.is_null() {
        return Ok(Value::UNDEFINED);
    }
    let pointer = owned.get();
    core::mem::forget(owned);
    // SAFETY: a live iterator owned by no one else now that `owned` is forgotten.
    unsafe { wrap::<icu::UBreakIterator>(rt, pointer) }
}

/// `segmentsCreate(segmenter, input)`: `IntlSegmenter::segment`'s clone of the segmenter's
/// iterator set to the UTF-16 units of `input`; `undefined` when ICU fails.
fn segments_create(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let segmenter = object::<icu::UBreakIterator>(rt, arg(args, 0))?;
    let text: Rc<[u16]> = Rc::from(text(rt, arg(args, 1))?);
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: a live iterator; ICU writes the status.
    let pointer = unsafe { icu::ubrk_clone(segmenter, &raw mut status) };
    // SAFETY: ICU hands over a fresh clone (or null); `Owned` closes it.
    let iterator = unsafe { icu::Owned::new(pointer, icu::ubrk_close) };
    if icu::failure(status) || iterator.is_null() {
        return Ok(Value::UNDEFINED);
    }
    let length = i32::try_from(text.len()).unwrap_or(i32::MAX);
    // SAFETY: a live iterator; the text lives in the payload as long as the iterator does.
    unsafe { icu::ubrk_setText(iterator.get(), text.as_ptr(), length, &raw mut status) };
    if icu::failure(status) {
        return Ok(Value::UNDEFINED);
    }
    alloc(rt, Breaker { iterator, text })
}

/// `segmentsContaining(segments, index)` for `0 <= index < length` (`IntlSegments::containing`):
/// the boundaries of the segment containing `index` and the rule status of its end.
fn segments_containing(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let index = int(rt, arg(args, 1))?;
    let segments = payload::<Breaker>(rt, &value)?;
    let iterator = segments.iterator.get();
    let length = i32::try_from(segments.text.len()).unwrap_or(i32::MAX);
    // `ubrk_following` moves a trail surrogate back to its lead, then to the next boundary;
    // `ubrk_previous` is the start of the segment containing `index`; stepping forward
    // again leaves the iterator on the segment's end, whose rule status gives isWordLike.
    // SAFETY: a live iterator over the payload's live text.
    let mut end = unsafe { icu::ubrk_following(iterator, index) };
    if end == icu::UBRK_DONE {
        end = length;
    }
    // SAFETY: as above.
    let mut start = unsafe { icu::ubrk_previous(iterator) };
    if start == icu::UBRK_DONE {
        start = 0;
    } else {
        // SAFETY: as above.
        let restored = unsafe { icu::ubrk_next(iterator) };
        if restored != icu::UBRK_DONE {
            end = restored;
        }
    }
    // SAFETY: as above.
    let status = unsafe { icu::ubrk_getRuleStatus(iterator) };
    ints(rt, &[start, end, status])
}

/// `segmentIteratorCreate(segments)` (`IntlSegments::createSegmentIterator`): a clone of the
/// segments' iterator moved to the first boundary, sharing its text; `undefined` when ICU
/// fails.
fn iterator_create(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let segments = payload::<Breaker>(rt, &value)?;
    let text = Rc::clone(&segments.text);
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: a live iterator; ICU writes the status.
    let pointer = unsafe { icu::ubrk_clone(segments.iterator.get(), &raw mut status) };
    // SAFETY: ICU hands over a fresh clone (or null) walking the shared text; `Owned` closes it.
    let iterator = unsafe { icu::Owned::new(pointer, icu::ubrk_close) };
    if icu::failure(status) || iterator.is_null() {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: a live iterator over the shared text, which the new payload keeps alive.
    unsafe { icu::ubrk_first(iterator.get()) };
    alloc(rt, Breaker { iterator, text })
}

/// `segmentIteratorNext(iterator)` (`IntlSegmentIterator::next`): the next segment's
/// boundaries and the rule status of its end, or `undefined` when the text is exhausted.
fn iterator_next(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let breaker = payload::<Breaker>(rt, &value)?;
    let iterator = breaker.iterator.get();
    // SAFETY: a live iterator over the payload's live text.
    let start = unsafe { icu::ubrk_current(iterator) };
    // SAFETY: as above.
    let end = unsafe { icu::ubrk_next(iterator) };
    if end == icu::UBRK_DONE {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: as above.
    let status = unsafe { icu::ubrk_getRuleStatus(iterator) };
    ints(rt, &[start, end, status])
}
