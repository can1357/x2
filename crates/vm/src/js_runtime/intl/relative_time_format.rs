//! `Intl.RelativeTimeFormat`'s ICU operations, as JSC's `IntlRelativeTimeFormat.cpp`
//! performs them: a `URelativeDateTimeFormatter` adopting a decimal `UNumberFormat` aligned to
//! `Intl.NumberFormat`'s defaults (locale-sensitive grouping), formatting with or without
//! `numeric: "auto"` phrases, and, for `formatToParts`, one pass over the formatted value's
//! fields that finds the numeric span and the number fields inside it. The formatted-value
//! result and constrained field position are opened once per formatter and reused, as JSC
//! caches them. Option reading and the part objects live in
//! `lib/ts/internal/intl/relative-time-format.ts`.

use abi::Value;
use objects::native::NativeObject;
use objects::{MethodDef, PyResult, Rt};

use super::number_format::text_and_ints;
use super::{alloc, arg, c_string, filled, flag, int, natives, number, payload};

pub(super) static FUNCTIONS: &[MethodDef] = natives! {
    "relativeTimeFormatOpen" => open(locale, style);
    "relativeTimeFormatFormat" => format(formatter, value, unit, numeric);
    "relativeTimeFormatToParts" => format_to_parts(formatter, value, unit, numeric);
};

/// `ureldatefmt_open`'s `UNUM_GROUPING_SIZE` / `UNUM_SECONDARY_GROUPING_SIZE` /
/// `UNUM_MINIMUM_GROUPING_DIGITS` value that makes grouping follow the locale.
const USE_LOCALE_DEFAULT: i32 = -2;

/// A relative date-time formatter with the result and field position its `formatToParts`
/// reuses (`m_relativeDateTimeFormatter`, `m_formattedResult`, `m_cfpos`).
struct RelativeTimeFormatter {
    formatter: icu::Owned<icu::URelativeDateTimeFormatter>,
    result: icu::Owned<icu::UFormattedRelativeDateTime>,
    position: icu::Owned<icu::UConstrainedFieldPosition>,
}

// SAFETY: the payload holds no GC references; dropping it only closes ICU objects, which runs
// no guest code and allocates nothing on the GC heap.
unsafe impl NativeObject for RelativeTimeFormatter {}

/// `relativeTimeFormatOpen(locale, style)`: the formatter for a locale (with its `-u-nu-`
/// extension, if any) and a `UDAT_STYLE_*`, or `undefined` when ICU fails.
fn open(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let locale = c_string(rt, arg(args, 0))?;
    let style = int(rt, arg(args, 1))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: no pattern or parse error wanted; NUL-terminated locale; ICU writes the status.
    let number_format = unsafe {
        icu::unum_open(icu::UNUM_DECIMAL, core::ptr::null(), 0, locale.as_ptr(), core::ptr::null_mut(), &raw mut status)
    };
    if icu::failure(status) || number_format.is_null() {
        // SAFETY: ICU returns null or a format owned here, closed at once.
        drop(unsafe { icu::Owned::new(number_format, icu::unum_close) });
        return Ok(Value::UNDEFINED);
    }
    for (attribute, value) in [
        (icu::UNUM_MIN_INTEGER_DIGITS, 1),
        (icu::UNUM_MIN_FRACTION_DIGITS, 0),
        (icu::UNUM_MAX_FRACTION_DIGITS, 3),
        (icu::UNUM_GROUPING_USED, 1),
        (icu::UNUM_GROUPING_SIZE, USE_LOCALE_DEFAULT),
        (icu::UNUM_SECONDARY_GROUPING_SIZE, USE_LOCALE_DEFAULT),
        (icu::UNUM_MINIMUM_GROUPING_DIGITS, USE_LOCALE_DEFAULT),
    ] {
        // SAFETY: a live number format.
        unsafe { icu::unum_setAttribute(number_format, attribute, value) };
    }
    // SAFETY: NUL-terminated locale; the formatter adopts the number format (also on
    // failure); ICU writes the status.
    let formatter = unsafe {
        icu::ureldatefmt_open(locale.as_ptr(), number_format, style, icu::UDISPCTX_CAPITALIZATION_FOR_STANDALONE, &raw mut status)
    };
    // SAFETY: the formatter (or null) is owned here and closed by `Owned`.
    let formatter = unsafe { icu::Owned::new(formatter, icu::ureldatefmt_close) };
    if icu::failure(status) || formatter.is_null() {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: ICU writes the status; the result (or null) is owned and closed by `Owned`.
    let result = unsafe { icu::Owned::new(icu::ureldatefmt_openResult(&raw mut status), icu::ureldatefmt_closeResult) };
    if icu::failure(status) || result.is_null() {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: ICU writes the status; the position (or null) is owned and closed by `Owned`.
    let position = unsafe { icu::Owned::new(icu::ucfpos_open(&raw mut status), icu::ucfpos_close) };
    if icu::failure(status) || position.is_null() {
        return Ok(Value::UNDEFINED);
    }
    alloc(rt, RelativeTimeFormatter { formatter, result, position })
}

/// `relativeTimeFormatFormat(formatter, value, unit, numeric)`: the text for a finite value
/// and a `UDAT_REL_UNIT_*` (`ureldatefmt_formatNumeric` when `numeric`, else
/// `ureldatefmt_format`), or `undefined` when ICU fails.
fn format(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = arg(args, 0);
    let formatter = payload::<RelativeTimeFormatter>(rt, &target)?.formatter.get();
    let value = number(rt, arg(args, 1))?;
    let unit = int(rt, arg(args, 2))?;
    let numeric = flag(arg(args, 3));
    let result = icu::fill_u16(|buffer, capacity, status| {
        // SAFETY: a live formatter; ICU writes at most `capacity` units.
        unsafe {
            if numeric {
                icu::ureldatefmt_formatNumeric(formatter, value, unit, buffer, capacity, status)
            } else {
                icu::ureldatefmt_format(formatter, value, unit, buffer, capacity, status)
            }
        }
    });
    filled(rt, result)
}

/// `relativeTimeFormatToParts(formatter, value, unit, numeric)`: `[text, numberStart,
/// numberEnd, field, begin, end, …]`, the formatted text, the span of its numeric field
/// (`-1, -1` when there is none, as for "tomorrow") and the number fields
/// (`UNumberFormatFields`) with spans relative to the numeric field, in ICU's order; or
/// `undefined` when ICU fails.
fn format_to_parts(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = arg(args, 0);
    let state = payload::<RelativeTimeFormatter>(rt, &target)?;
    let (formatter, result, position) = (state.formatter.get(), state.result.get(), state.position.get());
    let value = number(rt, arg(args, 1))?;
    let unit = int(rt, arg(args, 2))?;
    let numeric = flag(arg(args, 3));
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: a live formatter and result (reused, as JSC reuses it); ICU writes the status.
    unsafe {
        if numeric {
            icu::ureldatefmt_formatNumericToResult(formatter, value, unit, result, &raw mut status);
        } else {
            icu::ureldatefmt_formatToResult(formatter, value, unit, result, &raw mut status);
        }
    }
    if icu::failure(status) {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: a live result; the value it returns is owned by the result.
    let formatted = unsafe { icu::ureldatefmt_resultAsValue(result, &raw mut status) };
    if icu::failure(status) || formatted.is_null() {
        return Ok(Value::UNDEFINED);
    }
    let mut length = 0;
    // SAFETY: a live formatted value; ICU writes the length and status.
    let pointer = unsafe { icu::ufmtval_getString(formatted, &raw mut length, &raw mut status) };
    if icu::failure(status) || pointer.is_null() {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: ICU returns `length` valid units, alive as long as the result.
    let units = unsafe { core::slice::from_raw_parts(pointer, usize::try_from(length).unwrap_or(0)) }.to_vec();
    // SAFETY: a live position; ICU writes the status.
    unsafe { icu::ucfpos_reset(position, &raw mut status) };
    if icu::failure(status) {
        return Ok(Value::UNDEFINED);
    }
    let (mut number_start, mut number_end) = (-1, -1);
    let mut fields = Vec::new();
    // SAFETY: a live formatted value and position; ICU writes the status.
    while unsafe { icu::ufmtval_nextPosition(formatted, position, &raw mut status) } != 0 {
        if icu::failure(status) {
            return Ok(Value::UNDEFINED);
        }
        // SAFETY: a live position; ICU writes the status.
        let category = unsafe { icu::ucfpos_getCategory(position, &raw mut status) };
        // SAFETY: as above.
        let field = unsafe { icu::ucfpos_getField(position, &raw mut status) };
        let (mut begin, mut end) = (0, 0);
        // SAFETY: a live position; ICU writes both indexes and the status.
        unsafe { icu::ucfpos_getIndexes(position, &raw mut begin, &raw mut end, &raw mut status) };
        if icu::failure(status) {
            return Ok(Value::UNDEFINED);
        }
        if category == icu::UFIELD_CATEGORY_RELATIVE_DATETIME && field == icu::UDAT_REL_NUMERIC_FIELD {
            number_start = begin;
            number_end = end;
        } else if category == icu::UFIELD_CATEGORY_NUMBER && field >= 0 {
            fields.push((field, begin, end));
        }
    }
    let mut out = vec![number_start, number_end];
    if number_start >= 0 {
        for (field, begin, end) in fields {
            out.extend([field, begin - number_start, end - number_start]);
        }
    }
    text_and_ints(rt, &units, &out)
}
