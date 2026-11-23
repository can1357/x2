//! `Intl.ListFormat`'s ICU operations, as JSC's `IntlListFormat.cpp` performs them: the
//! `UListFormatter` of a type and width, `ulistfmt_format`, and the element spans of
//! `ulistfmt_formatStringsToResult` for `formatToParts`. Iterating the list, option reading
//! and the part objects live in `lib/ts/internal/intl/list-format.ts`.

use abi::Value;
use objects::list::{self, List};
use objects::{Gc, MethodDef, PyResult, Rt};

use super::number_format::{text_and_ints, utf16_length};
use super::{arg, c_string, filled, int, natives, object, text, type_error, wrap};

pub(super) static FUNCTIONS: &[MethodDef] = natives! {
    "listFormatOpen" => open(locale, kind, width);
    "listFormatFormat" => format(formatter, items);
    "listFormatToParts" => format_to_parts(formatter, items);
};

/// `listFormatOpen(locale, type, width)`: `ulistfmt_openForType` with a
/// `ULISTFMT_TYPE_*` and a `ULISTFMT_WIDTH_*`, or `undefined` when ICU fails.
fn open(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let locale = c_string(rt, arg(args, 0))?;
    let kind = int(rt, arg(args, 1))?;
    let width = int(rt, arg(args, 2))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: NUL-terminated locale; ICU writes the status.
    let pointer = unsafe { icu::ulistfmt_openForType(locale.as_ptr(), kind, width, &raw mut status) };
    if icu::failure(status) {
        // SAFETY: ICU returns null or a formatter owned here, closed at once.
        drop(unsafe { icu::Owned::new(pointer, icu::ulistfmt_close) });
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: a fresh formatter owned by no one else (or null).
    unsafe { wrap(rt, pointer) }
}

/// The strings of a JS array argument, as UTF-16.
fn items(rt: &mut Rt, value: Value) -> PyResult<Vec<Vec<u16>>> {
    let Some(array) = Gc::<List>::downcast(value) else {
        return Err(type_error(rt, "internal:icu: expected an array"));
    };
    let mut out = Vec::with_capacity(list::len(array));
    for index in 0..list::len(array) {
        let item = list::item_at(array, index).unwrap_or(Value::UNDEFINED);
        out.push(text(rt, item)?);
    }
    Ok(out)
}

/// `listFormatFormat(formatter, items)`: the list (`ulistfmt_format`), or `undefined` when
/// ICU fails.
fn format(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let formatter = object::<icu::UListFormatter>(rt, arg(args, 0))?;
    let items = items(rt, arg(args, 1))?;
    let pointers: Vec<*const u16> = items.iter().map(|item| item.as_ptr()).collect();
    let lengths: Vec<i32> = items.iter().map(|item| utf16_length(item)).collect();
    let count = i32::try_from(items.len()).unwrap_or(i32::MAX);
    let result = icu::fill_u16(|buffer, capacity, status| {
        // SAFETY: a live formatter; `count` strings with their lengths, alive across the
        // call; ICU writes at most `capacity` units.
        unsafe { icu::ulistfmt_format(formatter, pointers.as_ptr(), lengths.as_ptr(), count, buffer, capacity, status) }
    });
    filled(rt, result)
}

/// `listFormatToParts(formatter, items)`: `[text, begin, end, …]`, the list and the span of
/// each element field in order (`ulistfmt_formatStringsToResult`), or `undefined` when ICU
/// fails.
fn format_to_parts(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let formatter = object::<icu::UListFormatter>(rt, arg(args, 0))?;
    let items = items(rt, arg(args, 1))?;
    let pointers: Vec<*const u16> = items.iter().map(|item| item.as_ptr()).collect();
    let lengths: Vec<i32> = items.iter().map(|item| utf16_length(item)).collect();
    let count = i32::try_from(items.len()).unwrap_or(i32::MAX);
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: ICU writes the status; the result is owned (and closed) by `Owned`.
    let result = unsafe { icu::Owned::new(icu::ulistfmt_openResult(&raw mut status), icu::ulistfmt_closeResult) };
    if icu::failure(status) || result.is_null() {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: a live formatter and result; `count` strings with their lengths, alive across
    // the call; ICU writes the status.
    unsafe {
        icu::ulistfmt_formatStringsToResult(formatter, pointers.as_ptr(), lengths.as_ptr(), count, result.get(), &raw mut status);
    }
    if icu::failure(status) {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: a live result; the value it returns is owned by the result.
    let value = unsafe { icu::ulistfmt_resultAsValue(result.get(), &raw mut status) };
    if icu::failure(status) || value.is_null() {
        return Ok(Value::UNDEFINED);
    }
    let mut length = 0;
    // SAFETY: a live formatted value; ICU writes the length and status.
    let pointer = unsafe { icu::ufmtval_getString(value, &raw mut length, &raw mut status) };
    if icu::failure(status) || pointer.is_null() {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: ICU returns `length` valid units, alive as long as the result.
    let units = unsafe { core::slice::from_raw_parts(pointer, usize::try_from(length).unwrap_or(0)) }.to_vec();
    // SAFETY: ICU writes the status; the position is owned (and closed) by `Owned`.
    let position = unsafe { icu::Owned::new(icu::ucfpos_open(&raw mut status), icu::ucfpos_close) };
    if icu::failure(status) || position.is_null() {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: a live position; ICU writes the status.
    unsafe {
        icu::ucfpos_constrainField(position.get(), icu::UFIELD_CATEGORY_LIST, icu::ULISTFMT_ELEMENT_FIELD, &raw mut status);
    }
    if icu::failure(status) {
        return Ok(Value::UNDEFINED);
    }
    let mut spans = Vec::new();
    loop {
        // SAFETY: a live formatted value and position; ICU writes the status.
        let next = unsafe { icu::ufmtval_nextPosition(value, position.get(), &raw mut status) };
        if icu::failure(status) {
            return Ok(Value::UNDEFINED);
        }
        if next == 0 {
            break;
        }
        let (mut begin, mut end) = (0, 0);
        // SAFETY: a live position; ICU writes both indexes and the status.
        unsafe { icu::ucfpos_getIndexes(position.get(), &raw mut begin, &raw mut end, &raw mut status) };
        if icu::failure(status) {
            return Ok(Value::UNDEFINED);
        }
        spans.extend([begin, end]);
    }
    text_and_ints(rt, &units, &spans)
}
