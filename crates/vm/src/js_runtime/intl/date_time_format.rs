//! `Intl.DateTimeFormat`'s ICU operations, as JSC's `IntlDateTimeFormat.cpp` performs them:
//! the shared pattern generator (`IntlCache::getBestDateTimePattern`, matching hour-field
//! lengths), style patterns (`udat_open` with date and time styles, then `udat_toPattern`),
//! skeletons of patterns, the `UDateFormat` every instance formats with (proleptic Gregorian
//! over the ECMAScript range), field positions for `formatToParts`, and the interval formatter
//! behind `formatRange`. Option processing, pattern rewriting and the part objects live in
//! `lib/ts/internal/intl/date-time-format.ts`.
//!
//! Formatted text has ICU's narrow no-break and thin spaces replaced by plain spaces
//! (`replaceNarrowNoBreakSpaceOrThinSpaceWithNormalSpace`), which keeps every offset valid.

use std::cell::RefCell;
use std::ffi::CString;

use abi::Value;
use objects::{MethodDef, PyResult, Rt};

use super::{arg, array, c_string, filled, int, natives, number, object, string, strings, text, wrap};
use crate::js_runtime::int_value;

pub(super) static FUNCTIONS: &[MethodDef] = natives! {
    "dtfCalendars" => calendars(locale);
    "dtfBestPattern" => best_pattern(locale, skeleton);
    "dtfStylePattern" => style_pattern(time_style, date_style, locale, time_zone);
    "dtfSkeleton" => skeleton(pattern);
    "dtfOpen" => open(locale, time_zone, pattern);
    "dtfFormat" => format(formatter, value);
    "dtfFormatToParts" => format_to_parts(formatter, value);
    "dtfCalendarYear" => calendar_year(formatter, value);
    "dtfIntervalOpen" => interval_open(formatter, locale, time_zone);
    "dtfFormatRange" => format_range(interval, formatter, start, end);
};

/// `minECMAScriptTime`: where the Julian cutover goes so the calendar stays Gregorian.
const MIN_ECMASCRIPT_TIME: f64 = -8.64e15;
/// The Gregorian reform (1582-10-15) in UTC, plus one day: dates from here on format the same
/// whatever the calendar's cutover (`definitelyAfterGregorianCalendarChangeDate`).
const AFTER_GREGORIAN_CHANGE: f64 = -12_219_292_800_000.0 + 86_400_000.0;

/// `UFIELD_CATEGORY_DATE_INTERVAL_SPAN` as JS sees it in `dtfFormatRange`'s positions.
const DATE_INTERVAL_SPAN: i32 = icu::UFIELD_CATEGORY_DATE_INTERVAL_SPAN;

/// Replaces U+202F NARROW NO-BREAK SPACE and U+2009 THIN SPACE with U+0020.
fn normalize_spaces(units: &mut [u16]) {
    for unit in units {
        if *unit == 0x202F || *unit == 0x2009 {
            *unit = 0x20;
        }
    }
}

/// The length of UTF-16 text as ICU takes it.
fn length(units: &[u16]) -> i32 {
    units.len() as i32
}

// ---------------------------------------------------------------------------------------
// The shared pattern generator (`IntlCache`).
// ---------------------------------------------------------------------------------------

thread_local! {
    /// The last pattern generator opened and its locale (`m_cachedDateTimePatternGenerator`).
    static GENERATOR: RefCell<Option<(CString, icu::Owned<icu::UDateTimePatternGenerator>)>> =
        const { RefCell::new(None) };
}

/// Runs `body` on the shared pattern generator for `locale` (`IntlCache::
/// getSharedPatternGenerator`: the last locale's generator is kept, another locale replaces
/// it); `None` when ICU cannot open one.
pub(super) fn with_generator<R>(
    locale: &CString,
    body: impl FnOnce(*mut icu::UDateTimePatternGenerator) -> Option<R>,
) -> Option<R> {
    GENERATOR.with_borrow_mut(|slot| {
        if slot.as_ref().is_none_or(|(cached, _)| cached != locale) {
            let mut status = icu::U_ZERO_ERROR;
            // SAFETY: NUL-terminated locale; ICU writes the status.
            let generator = unsafe { icu::udatpg_open(locale.as_ptr(), &raw mut status) };
            // SAFETY: the generator (or null) is owned here and closed by `Owned`.
            let generator = unsafe { icu::Owned::new(generator, icu::udatpg_close) };
            if icu::failure(status) || generator.is_null() {
                return None;
            }
            *slot = Some((locale.clone(), generator));
        }
        let generator = slot.as_ref().map(|(_, generator)| generator.get())?;
        body(generator)
    })
}

/// `IntlCache::getBestDateTimePattern`: the generator's best pattern for `skeleton` in
/// `locale`, with `UDATPG_MATCH_HOUR_FIELD_LENGTH`.
fn best_pattern_for(locale: &CString, skeleton: &[u16]) -> Option<Vec<u16>> {
    with_generator(locale, |generator| {
        icu::fill_u16(|buffer, capacity, status| {
            // SAFETY: a live generator; `skeleton` is live for the call; ICU writes at most
            // `capacity` units.
            unsafe {
                icu::udatpg_getBestPatternWithOptions(
                    generator,
                    skeleton.as_ptr(),
                    length(skeleton),
                    icu::UDATPG_MATCH_HOUR_FIELD_LENGTH,
                    buffer,
                    capacity,
                    status,
                )
            }
        })
        .ok()
    })
}

/// `udat_toPattern` (not localized).
fn pattern_of(formatter: *const icu::UDateFormat) -> Option<Vec<u16>> {
    icu::fill_u16(|buffer, capacity, status| {
        // SAFETY: a live formatter; ICU writes at most `capacity` units.
        unsafe { icu::udat_toPattern(formatter, 0, buffer, capacity, status) }
    })
    .ok()
}

/// `udatpg_getSkeleton(nullptr, pattern)`.
fn skeleton_of(pattern: &[u16]) -> Option<Vec<u16>> {
    icu::fill_u16(|buffer, capacity, status| {
        // SAFETY: no generator is needed; `pattern` is live for the call; ICU writes at most
        // `capacity` units.
        unsafe {
            icu::udatpg_getSkeleton(core::ptr::null_mut(), pattern.as_ptr(), length(pattern), buffer, capacity, status)
        }
    })
    .ok()
}

/// An optional UTF-16 result.
fn optional_string(rt: &mut Rt, units: Option<Vec<u16>>) -> PyResult<Value> {
    match units {
        Some(units) => string(rt, &units),
        None => Ok(Value::UNDEFINED),
    }
}

// ---------------------------------------------------------------------------------------
// Natives.
// ---------------------------------------------------------------------------------------

/// `dtfCalendars(locale)`: ICU's calendar keywords for the locale (not only the commonly used
/// ones), its default first (`localeData` for `ca` maps them).
fn calendars(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let locale = c_string(rt, arg(args, 0))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: static keyword, NUL-terminated locale; ICU writes the status.
    let values = unsafe { icu::ucal_getKeywordValuesForLocale(c"calendar".as_ptr(), locale.as_ptr(), 0, &raw mut status) };
    // SAFETY: the enumeration is handed over and closed.
    let values = unsafe { icu::take_strings(values) }.unwrap_or_default();
    strings(rt, &values)
}

/// `dtfBestPattern(locale, skeleton)`: the best pattern, or `undefined` when ICU fails.
fn best_pattern(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let locale = c_string(rt, arg(args, 0))?;
    let skeleton = text(rt, arg(args, 1))?;
    let pattern = best_pattern_for(&locale, &skeleton);
    optional_string(rt, pattern)
}

/// `dtfStylePattern(timeStyle, dateStyle, locale, timeZone)`: the pattern of
/// `udat_open(timeStyle, dateStyle, …)` (styles as `UDateFormatStyle`, `-1` for none), or
/// `undefined`.
fn style_pattern(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let time_style = int(rt, arg(args, 0))?;
    let date_style = int(rt, arg(args, 1))?;
    let locale = c_string(rt, arg(args, 2))?;
    let zone = text(rt, arg(args, 3))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: NUL-terminated locale; `zone` is live for the call; no pattern.
    let formatter = unsafe {
        icu::udat_open(
            time_style,
            date_style,
            locale.as_ptr(),
            zone.as_ptr(),
            length(&zone),
            core::ptr::null(),
            -1,
            &raw mut status,
        )
    };
    // SAFETY: the formatter is owned here and closed by `Owned`.
    let formatter = unsafe { icu::Owned::new(formatter, icu::udat_close) };
    if icu::failure(status) || formatter.is_null() {
        return Ok(Value::UNDEFINED);
    }
    let pattern = pattern_of(formatter.get());
    optional_string(rt, pattern)
}

/// `dtfSkeleton(pattern)`: the pattern's skeleton, or `undefined`.
fn skeleton(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let pattern = text(rt, arg(args, 0))?;
    let skeleton = skeleton_of(&pattern);
    optional_string(rt, skeleton)
}

/// `dtfOpen(locale, timeZone, pattern)` (`openDateFormat`): a `UDateFormat` whose calendar
/// is Gregorian from the start of ECMAScript time, or `undefined`.
fn open(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let locale = c_string(rt, arg(args, 0))?;
    let zone = text(rt, arg(args, 1))?;
    let pattern = text(rt, arg(args, 2))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: NUL-terminated locale; `zone` and `pattern` are live for the call.
    let formatter = unsafe {
        icu::udat_open(
            icu::UDAT_PATTERN,
            icu::UDAT_PATTERN,
            locale.as_ptr(),
            zone.as_ptr(),
            length(&zone),
            pattern.as_ptr(),
            length(&pattern),
            &raw mut status,
        )
    };
    if icu::failure(status) {
        if !formatter.is_null() {
            // SAFETY: a formatter ICU returned and nothing else owns.
            unsafe { icu::udat_close(formatter) };
        }
        return Ok(Value::UNDEFINED);
    }
    if !formatter.is_null() {
        let mut ignored = icu::U_ZERO_ERROR;
        // SAFETY: a live formatter owns its calendar; changing the cutover is allowed on it.
        // "Unsupported calendar" is ignored, as JSC ignores it.
        unsafe {
            let calendar = icu::udat_getCalendar(formatter).cast_mut();
            icu::ucal_setGregorianChange(calendar, MIN_ECMASCRIPT_TIME, &raw mut ignored);
        }
    }
    // SAFETY: a fresh formatter owned by no one else.
    unsafe { wrap::<icu::UDateFormat>(rt, formatter) }
}

/// `dtfFormat(formatter, value)`: `udat_format`, or `undefined`.
fn format(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let formatter = object::<icu::UDateFormat>(rt, arg(args, 0))?;
    let value = number(rt, arg(args, 1))?;
    let result = icu::fill_u16(|buffer, capacity, status| {
        // SAFETY: a live formatter; ICU writes at most `capacity` units.
        unsafe { icu::udat_format(formatter, value, buffer, capacity, core::ptr::null_mut(), status) }
    })
    .map(|mut units| {
        normalize_spaces(&mut units);
        units
    });
    filled(rt, result)
}

/// `dtfFormatToParts(formatter, value)`: `[text, field, begin, end, …]` from
/// `udat_formatForFields` in the iterator's order, or `undefined`.
fn format_to_parts(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let formatter = object::<icu::UDateFormat>(rt, arg(args, 0))?;
    let value = number(rt, arg(args, 1))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: ICU writes the status.
    let fields = unsafe { icu::ufieldpositer_open(&raw mut status) };
    // SAFETY: the iterator is owned here and closed by `Owned`.
    let fields = unsafe { icu::Owned::new(fields, icu::ufieldpositer_close) };
    if icu::failure(status) || fields.is_null() {
        return Ok(Value::UNDEFINED);
    }
    let iterator = fields.get();
    let Ok(mut units) = icu::fill_u16(|buffer, capacity, status| {
        // SAFETY: a live formatter and iterator; ICU writes at most `capacity` units.
        unsafe { icu::udat_formatForFields(formatter, value, buffer, capacity, iterator, status) }
    }) else {
        return Ok(Value::UNDEFINED);
    };
    normalize_spaces(&mut units);
    let mut positions = Vec::new();
    loop {
        let (mut begin, mut end) = (0, 0);
        // SAFETY: a live iterator; ICU writes both indexes.
        let field = unsafe { icu::ufieldpositer_next(iterator, &raw mut begin, &raw mut end) };
        if field < 0 {
            break;
        }
        positions.extend([field, begin, end]);
    }
    text_and_ints(rt, &units, None, &positions)
}

/// `[text, flag?, ints…]`, the text rooted while the array is built.
fn text_and_ints(rt: &mut Rt, units: &[u16], flag: Option<bool>, ints: &[i32]) -> PyResult<Value> {
    abi::rooted(rt, 1, |rt, roots| {
        let text = string(rt, units)?;
        roots.set(0, text);
        let mut items = Vec::with_capacity(ints.len() + 2);
        items.push(text);
        if let Some(flag) = flag {
            items.push(Value::from_bool(flag));
        }
        items.extend(ints.iter().map(|&item| int_value(i64::from(item))));
        array(rt, &items)
    })
}

/// `dtfCalendarYear(formatter, value)`: `UCAL_YEAR` of the formatter's calendar at `value`
/// (`flippedEraOverrideYear`), or `undefined`.
fn calendar_year(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let formatter = object::<icu::UDateFormat>(rt, arg(args, 0))?;
    let value = number(rt, arg(args, 1))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: a live formatter owns its calendar; the clone is ours.
    let calendar = unsafe { icu::ucal_clone(icu::udat_getCalendar(formatter), &raw mut status) };
    // SAFETY: the clone is owned here and closed by `Owned`.
    let calendar = unsafe { icu::Owned::new(calendar, icu::ucal_close) };
    if icu::failure(status) || calendar.is_null() {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: a live calendar; ICU writes the status.
    let year = unsafe {
        icu::ucal_setMillis(calendar.get(), value, &raw mut status);
        icu::ucal_get(calendar.get(), icu::UCAL_YEAR, &raw mut status)
    };
    if icu::failure(status) {
        return Ok(Value::UNDEFINED);
    }
    Ok(int_value(i64::from(year)))
}

/// `dtfIntervalOpen(formatter, locale, timeZone)` (`createDateIntervalFormatIfNecessary`): a
/// `UDateIntervalFormat` for the skeleton of the formatter's pattern, or `undefined`.
fn interval_open(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let formatter = object::<icu::UDateFormat>(rt, arg(args, 0))?;
    let locale = c_string(rt, arg(args, 1))?;
    let zone = text(rt, arg(args, 2))?;
    let Some(pattern) = pattern_of(formatter) else {
        return Ok(Value::UNDEFINED);
    };
    let Some(skeleton) = skeleton_of(&pattern) else {
        return Ok(Value::UNDEFINED);
    };
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: NUL-terminated locale; `skeleton` and `zone` are live for the call.
    let interval = unsafe {
        icu::udtitvfmt_open(locale.as_ptr(), skeleton.as_ptr(), length(&skeleton), zone.as_ptr(), length(&zone), &raw mut status)
    };
    if icu::failure(status) {
        if !interval.is_null() {
            // SAFETY: an interval formatter ICU returned and nothing else owns.
            unsafe { icu::udtitvfmt_close(interval) };
        }
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: a fresh interval formatter owned by no one else.
    unsafe { wrap::<icu::UDateIntervalFormat>(rt, interval) }
}

/// A clone of `calendar` set to `date` (`createCalendarForDate`).
fn calendar_at(calendar: *const icu::UCalendar, date: f64) -> Option<icu::Owned<icu::UCalendar>> {
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: a live calendar; the clone is ours.
    let clone = unsafe { icu::ucal_clone(calendar, &raw mut status) };
    // SAFETY: the clone is owned here and closed by `Owned`.
    let clone = unsafe { icu::Owned::new(clone, icu::ucal_close) };
    if icu::failure(status) || clone.is_null() {
        return None;
    }
    // SAFETY: a live calendar; ICU writes the status.
    unsafe { icu::ucal_setMillis(clone.get(), date, &raw mut status) };
    if icu::failure(status) {
        return None;
    }
    Some(clone)
}

/// `dtfFormatRange(interval, formatter, start, end)` (`formattedValueFromDateRange` and the
/// position walk of `buildFormattedDateIntervalParts`): `[text, practicallyEqual, category,
/// field, begin, end, …]` over every position in ICU's order, or `undefined`. Dates before
/// the Gregorian reform format through clones of the formatter's (proleptic) calendar.
fn format_range(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let interval = object::<icu::UDateIntervalFormat>(rt, arg(args, 0))?;
    let formatter = object::<icu::UDateFormat>(rt, arg(args, 1))?;
    let start = number(rt, arg(args, 2))?;
    let end = number(rt, arg(args, 3))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: ICU writes the status.
    let result = unsafe { icu::udtitvfmt_openResult(&raw mut status) };
    // SAFETY: the result is owned here and closed by `Owned`.
    let result = unsafe { icu::Owned::new(result, icu::udtitvfmt_closeResult) };
    if icu::failure(status) || result.is_null() {
        return Ok(Value::UNDEFINED);
    }
    if start >= AFTER_GREGORIAN_CHANGE {
        // SAFETY: a live interval formatter and result; ICU writes the status.
        unsafe { icu::udtitvfmt_formatToResult(interval, start, end, result.get(), &raw mut status) };
    } else {
        // SAFETY: a live formatter owns its calendar.
        let calendar = unsafe { icu::udat_getCalendar(formatter) };
        let (Some(from), Some(to)) = (calendar_at(calendar, start), calendar_at(calendar, end)) else {
            return Ok(Value::UNDEFINED);
        };
        // SAFETY: live interval formatter, calendars and result; ICU writes the status.
        unsafe {
            icu::udtitvfmt_formatCalendarToResult(interval, from.get(), to.get(), result.get(), &raw mut status);
        }
    }
    if icu::failure(status) {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: a live result; the value it returns is owned by the result.
    let value = unsafe { icu::udtitvfmt_resultAsValue(result.get(), &raw mut status) };
    if icu::failure(status) || value.is_null() {
        return Ok(Value::UNDEFINED);
    }
    let mut count = 0;
    // SAFETY: a live formatted value; ICU writes the length and status.
    let pointer = unsafe { icu::ufmtval_getString(value, &raw mut count, &raw mut status) };
    if icu::failure(status) || pointer.is_null() {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: ICU returns `count` valid units owned by the result, which outlives this copy.
    let mut units = unsafe { core::slice::from_raw_parts(pointer, count.max(0) as usize) }.to_vec();
    normalize_spaces(&mut units);

    // SAFETY: ICU writes the status.
    let position = unsafe { icu::ucfpos_open(&raw mut status) };
    // SAFETY: the position is owned here and closed by `Owned`.
    let position = unsafe { icu::Owned::new(position, icu::ucfpos_close) };
    if icu::failure(status) || position.is_null() {
        return Ok(Value::UNDEFINED);
    }
    let mut positions = Vec::new();
    let mut has_span = false;
    loop {
        // SAFETY: a live formatted value and position; ICU writes the status.
        let next = unsafe { icu::ufmtval_nextPosition(value, position.get(), &raw mut status) };
        if icu::failure(status) {
            return Ok(Value::UNDEFINED);
        }
        if next == 0 {
            break;
        }
        let (mut begin, mut limit) = (0, 0);
        // SAFETY: a live position; ICU writes the indexes and status.
        let (category, field) = unsafe {
            let category = icu::ucfpos_getCategory(position.get(), &raw mut status);
            let field = icu::ucfpos_getField(position.get(), &raw mut status);
            icu::ucfpos_getIndexes(position.get(), &raw mut begin, &raw mut limit, &raw mut status);
            (category, field)
        };
        if icu::failure(status) {
            return Ok(Value::UNDEFINED);
        }
        has_span |= category == DATE_INTERVAL_SPAN;
        positions.extend([category, field, begin, limit]);
    }
    text_and_ints(rt, &units, Some(!has_span), &positions)
}

