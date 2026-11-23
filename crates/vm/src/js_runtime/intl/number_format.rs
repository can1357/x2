//! `Intl.NumberFormat` (JSC's `IntlNumberFormat`): `UNumberFormatter`s and
//! `UNumberRangeFormatter`s opened from the skeletons `internal:intl/number-format` builds,
//! and the formatting calls JSC makes on them. A number operand is either a double
//! (`unumf_formatDouble`) or, for BigInts and numeric strings, the decimal text JSC hands to
//! `unumf_formatDecimal`; the JS side passes a number or a string accordingly.
//!
//! Field positions come back flattened after the formatted text, as
//! `[text, field, begin, end, …]` (ICU's iteration order); range parts add the field
//! category: `[text, category, field, begin, end, …]`, keeping only the number fields and
//! the number-range spans, as JSC does. Flattening nested fields into parts is the JS side's.

use abi::Value;
use objects::list;
use objects::{MethodDef, PyResult, Rt};

use super::{arg, c_string, filled, natives, number, object, rust, string, text, wrap};

pub(super) static FUNCTIONS: &[MethodDef] = natives! {
    "numberFormatOpen" => open(skeleton, locale);
    "numberFormatRangeOpen" => open_range(skeleton, collapse, identity_fallback, locale);
    "numberFormatFormat" => format(formatter, value);
    "numberFormatToParts" => format_to_parts(formatter, value);
    "numberFormatRange" => format_range(formatter, start, end);
    "numberFormatRangeToParts" => format_range_to_parts(formatter, start, end);
};

// ---------------------------------------------------------------------------------------
// Operands.
// ---------------------------------------------------------------------------------------

/// A number to format: a double, or decimal text (`IntlMathematicalValue`'s string form).
pub(super) enum Operand {
    /// `unumf_formatDouble`'s operand.
    Double(f64),
    /// `unumf_formatDecimal`'s operand: ASCII decimal text (`-0`, `nan`, `infinity`, digits).
    Decimal(String),
}

impl Operand {
    /// The operand in `value`: decimal text for a string, else the number (callers convert
    /// first, so no guest conversion runs here).
    pub(super) fn from_value(rt: &mut Rt, value: Value) -> PyResult<Self> {
        if value.is_str() {
            return Ok(Self::Decimal(rust(rt, value)?));
        }
        Ok(Self::Double(number(rt, value)?))
    }
}

/// The ICU length of ASCII decimal text.
fn decimal_length(text: &str) -> i32 {
    i32::try_from(text.len()).unwrap_or(i32::MAX)
}

// ---------------------------------------------------------------------------------------
// Formatters.
// ---------------------------------------------------------------------------------------

/// `numberFormatOpen(skeleton, locale)`: `unumf_openForSkeletonAndLocale`, or `undefined`.
fn open(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let skeleton = text(rt, arg(args, 0))?;
    let locale = c_string(rt, arg(args, 1))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: the skeleton outlives the call; NUL-terminated locale; ICU writes the status.
    let pointer = unsafe {
        icu::unumf_openForSkeletonAndLocale(skeleton.as_ptr(), utf16_length(&skeleton), locale.as_ptr(), &raw mut status)
    };
    // SAFETY: ICU hands over a fresh formatter (or null); `Owned` closes it on failure.
    let owned = unsafe { icu::Owned::new(pointer, icu::unumf_close) };
    if icu::failure(status) || owned.is_null() {
        return Ok(Value::UNDEFINED);
    }
    let pointer = owned.get();
    core::mem::forget(owned);
    // SAFETY: a live formatter owned by no one else now that `owned` is forgotten.
    unsafe { wrap::<icu::UNumberFormatter>(rt, pointer) }
}

/// `numberFormatRangeOpen(skeleton, collapse, identityFallback, locale)`:
/// `unumrf_openForSkeletonWithCollapseAndIdentityFallback`, or `undefined`.
fn open_range(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let skeleton = text(rt, arg(args, 0))?;
    let collapse = super::int(rt, arg(args, 1))?;
    let identity_fallback = super::int(rt, arg(args, 2))?;
    let locale = c_string(rt, arg(args, 3))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: the skeleton outlives the call; NUL-terminated locale; a null parse-error
    // pointer is allowed; ICU writes the status.
    let pointer = unsafe {
        icu::unumrf_openForSkeletonWithCollapseAndIdentityFallback(
            skeleton.as_ptr(),
            utf16_length(&skeleton),
            collapse,
            identity_fallback,
            locale.as_ptr(),
            core::ptr::null_mut(),
            &raw mut status,
        )
    };
    // SAFETY: ICU hands over a fresh formatter (or null); `Owned` closes it on failure.
    let owned = unsafe { icu::Owned::new(pointer, icu::unumrf_close) };
    if icu::failure(status) || owned.is_null() {
        return Ok(Value::UNDEFINED);
    }
    let pointer = owned.get();
    core::mem::forget(owned);
    // SAFETY: a live range formatter owned by no one else now that `owned` is forgotten.
    unsafe { wrap::<icu::UNumberRangeFormatter>(rt, pointer) }
}

/// The ICU length of UTF-16 text.
pub(super) fn utf16_length(units: &[u16]) -> i32 {
    i32::try_from(units.len()).unwrap_or(i32::MAX)
}

// ---------------------------------------------------------------------------------------
// Single numbers.
// ---------------------------------------------------------------------------------------

/// Formats `operand` with `formatter` into a fresh `UFormattedNumber`; `None` when ICU fails.
pub(super) fn formatted_number(
    formatter: *const icu::UNumberFormatter,
    operand: &Operand,
) -> Option<icu::Owned<icu::UFormattedNumber>> {
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: ICU writes the status; the result is owned (and closed) by `Owned`.
    let result = unsafe { icu::Owned::new(icu::unumf_openResult(&raw mut status), icu::unumf_closeResult) };
    if icu::failure(status) || result.is_null() {
        return None;
    }
    match operand {
        // SAFETY: a live formatter and result; ICU writes the status.
        Operand::Double(value) => unsafe { icu::unumf_formatDouble(formatter, *value, result.get(), &raw mut status) },
        // SAFETY: as above; the decimal text outlives the call and its length is exact.
        Operand::Decimal(digits) => unsafe {
            icu::unumf_formatDecimal(formatter, digits.as_ptr().cast(), decimal_length(digits), result.get(), &raw mut status);
        },
    }
    if icu::failure(status) {
        return None;
    }
    Some(result)
}

/// The text of a formatted number (`unumf_resultToString`).
pub(super) fn formatted_text(result: &icu::Owned<icu::UFormattedNumber>) -> Result<Vec<u16>, icu::UErrorCode> {
    // SAFETY: a live result; `fill_u16` passes a buffer of the given capacity.
    icu::fill_u16(|buffer, capacity, status| unsafe { icu::unumf_resultToString(result.get(), buffer, capacity, status) })
}

/// The field positions of a formatted number (`unumf_resultGetAllFieldPositions`), flattened
/// as `[field, begin, end, …]` in ICU's order; `None` when ICU fails.
pub(super) fn formatted_fields(result: &icu::Owned<icu::UFormattedNumber>) -> Option<Vec<i32>> {
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: ICU writes the status; the iterator is owned (and closed) by `Owned`.
    let iterator = unsafe { icu::Owned::new(icu::ufieldpositer_open(&raw mut status), icu::ufieldpositer_close) };
    if icu::failure(status) || iterator.is_null() {
        return None;
    }
    // SAFETY: a live result and iterator; ICU writes the status.
    unsafe { icu::unumf_resultGetAllFieldPositions(result.get(), iterator.get(), &raw mut status) };
    if icu::failure(status) {
        return None;
    }
    let mut fields = Vec::new();
    loop {
        let mut begin = 0;
        let mut end = 0;
        // SAFETY: a live iterator; ICU writes both indexes.
        let field = unsafe { icu::ufieldpositer_next(iterator.get(), &raw mut begin, &raw mut end) };
        if field < 0 {
            return Some(fields);
        }
        fields.extend([field, begin, end]);
    }
}

/// A JS array holding `text` (UTF-16) followed by the numbers `items`.
pub(super) fn text_and_ints(rt: &mut Rt, units: &[u16], items: &[i32]) -> PyResult<Value> {
    abi::rooted(rt, 1, |rt, roots| {
        let out = list::with_capacity(rt, items.len() + 1)?;
        roots.set(0, out.value(rt));
        let first = string(rt, units)?;
        list::append(rt, out, first)?;
        for &item in items {
            list::append(rt, out, crate::js_runtime::int_value(i64::from(item)))?;
        }
        Ok(out.value(rt))
    })
}

/// `numberFormatFormat(formatter, value)`: the formatted text (JSC's `format`), or
/// `undefined` when ICU fails.
fn format(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let formatter = object::<icu::UNumberFormatter>(rt, arg(args, 0))?;
    let operand = Operand::from_value(rt, arg(args, 1))?;
    let Some(result) = formatted_number(formatter, &operand) else {
        return Ok(Value::UNDEFINED);
    };
    filled(rt, formatted_text(&result))
}

/// `numberFormatToParts(formatter, value)`: `[text, field, begin, end, …]` (JSC's
/// `formatToParts` before flattening), or `undefined` when ICU fails.
fn format_to_parts(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let formatter = object::<icu::UNumberFormatter>(rt, arg(args, 0))?;
    let operand = Operand::from_value(rt, arg(args, 1))?;
    let Some(result) = formatted_number(formatter, &operand) else {
        return Ok(Value::UNDEFINED);
    };
    let Ok(units) = formatted_text(&result) else {
        return Ok(Value::UNDEFINED);
    };
    let Some(fields) = formatted_fields(&result) else {
        return Ok(Value::UNDEFINED);
    };
    text_and_ints(rt, &units, &fields)
}

// ---------------------------------------------------------------------------------------
// Ranges.
// ---------------------------------------------------------------------------------------

/// Formats the range `start`–`end` with `formatter` into a fresh `UFormattedNumberRange`;
/// `None` when ICU fails. Both operands are doubles or both decimal text, as JSC passes them.
pub(super) fn formatted_range(
    formatter: *const icu::UNumberRangeFormatter,
    start: &Operand,
    end: &Operand,
) -> Option<icu::Owned<icu::UFormattedNumberRange>> {
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: ICU writes the status; the result is owned (and closed) by `Owned`.
    let result = unsafe { icu::Owned::new(icu::unumrf_openResult(&raw mut status), icu::unumrf_closeResult) };
    if icu::failure(status) || result.is_null() {
        return None;
    }
    match (start, end) {
        // SAFETY: a live formatter and result; ICU writes the status.
        (Operand::Double(first), Operand::Double(second)) => unsafe {
            icu::unumrf_formatDoubleRange(formatter, *first, *second, result.get(), &raw mut status);
        },
        _ => {
            let first = decimal_text(start);
            let second = decimal_text(end);
            // SAFETY: as above; both texts outlive the call and their lengths are exact.
            unsafe {
                icu::unumrf_formatDecimalRange(
                    formatter,
                    first.as_ptr().cast(),
                    decimal_length(&first),
                    second.as_ptr().cast(),
                    decimal_length(&second),
                    result.get(),
                    &raw mut status,
                );
            }
        }
    }
    if icu::failure(status) {
        return None;
    }
    Some(result)
}

/// An operand as decimal text (`ensureNonDouble`). The JS side converts doubles itself
/// before mixing them with decimals; a double reaching here is finite and not `-0`.
fn decimal_text(operand: &Operand) -> String {
    match operand {
        Operand::Decimal(digits) => digits.clone(),
        Operand::Double(value) => format!("{value}"),
    }
}

/// The formatted value of a range result and its text; `None` when ICU fails.
fn range_value(result: &icu::Owned<icu::UFormattedNumberRange>) -> Option<(*const icu::UFormattedValue, Vec<u16>)> {
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: a live result; the value it returns is owned by the result.
    let value = unsafe { icu::unumrf_resultAsValue(result.get(), &raw mut status) };
    if icu::failure(status) || value.is_null() {
        return None;
    }
    let mut length = 0;
    // SAFETY: a live formatted value; ICU writes the length and status.
    let pointer = unsafe { icu::ufmtval_getString(value, &raw mut length, &raw mut status) };
    if icu::failure(status) || pointer.is_null() {
        return None;
    }
    // SAFETY: ICU returns `length` valid units, alive as long as the result.
    let units = unsafe { core::slice::from_raw_parts(pointer, usize::try_from(length).unwrap_or(0)) }.to_vec();
    Some((value, units))
}

/// `numberFormatRange(formatter, start, end)`: the formatted range, or `undefined` when ICU
/// fails.
fn format_range(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let formatter = object::<icu::UNumberRangeFormatter>(rt, arg(args, 0))?;
    let start = Operand::from_value(rt, arg(args, 1))?;
    let end = Operand::from_value(rt, arg(args, 2))?;
    let Some(result) = formatted_range(formatter, &start, &end) else {
        return Ok(Value::UNDEFINED);
    };
    match range_value(&result) {
        Some((_, units)) => string(rt, &units),
        None => Ok(Value::UNDEFINED),
    }
}

/// `numberFormatRangeToParts(formatter, start, end)`: `[text, category, field, begin, end,
/// …]` for the number fields and number-range spans, or `undefined` when ICU fails.
fn format_range_to_parts(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let formatter = object::<icu::UNumberRangeFormatter>(rt, arg(args, 0))?;
    let start = Operand::from_value(rt, arg(args, 1))?;
    let end = Operand::from_value(rt, arg(args, 2))?;
    let Some(result) = formatted_range(formatter, &start, &end) else {
        return Ok(Value::UNDEFINED);
    };
    let Some((value, units)) = range_value(&result) else {
        return Ok(Value::UNDEFINED);
    };
    let Some(fields) = range_fields(value) else {
        return Ok(Value::UNDEFINED);
    };
    text_and_ints(rt, &units, &fields)
}

/// The number fields and number-range spans of a formatted range, as
/// `[category, field, begin, end, …]`; `None` when ICU fails.
fn range_fields(value: *const icu::UFormattedValue) -> Option<Vec<i32>> {
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: ICU writes the status; the position is owned (and closed) by `Owned`.
    let position = unsafe { icu::Owned::new(icu::ucfpos_open(&raw mut status), icu::ucfpos_close) };
    if icu::failure(status) || position.is_null() {
        return None;
    }
    let mut fields = Vec::new();
    loop {
        // SAFETY: a live formatted value and position; ICU writes the status.
        let next = unsafe { icu::ufmtval_nextPosition(value, position.get(), &raw mut status) };
        if icu::failure(status) {
            return None;
        }
        if next == 0 {
            return Some(fields);
        }
        // SAFETY: a live position; ICU writes the status.
        let category = unsafe { icu::ucfpos_getCategory(position.get(), &raw mut status) };
        // SAFETY: as above.
        let field = unsafe { icu::ucfpos_getField(position.get(), &raw mut status) };
        let mut begin = 0;
        let mut end = 0;
        // SAFETY: as above; ICU writes both indexes.
        unsafe { icu::ucfpos_getIndexes(position.get(), &raw mut begin, &raw mut end, &raw mut status) };
        if icu::failure(status) {
            return None;
        }
        if category != icu::UFIELD_CATEGORY_NUMBER && category != icu::UFIELD_CATEGORY_NUMBER_RANGE_SPAN {
            continue;
        }
        if category == icu::UFIELD_CATEGORY_NUMBER && field < 0 {
            continue;
        }
        fields.extend([category, field, begin, end]);
    }
}
