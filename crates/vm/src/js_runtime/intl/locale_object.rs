//! `Intl.Locale`'s ICU operations, as JSC's `IntlLocale.cpp` performs them over ICU locale
//! IDs: building the ID (`LocaleIDBuilder`: parse, canonicalize, set keywords), the tag and
//! its parts (`toString`, `baseName`, `maximize`/`minimize` with their fallbacks for
//! non-Unicode extensions ICU cannot print), keyword values, and the locale-info queries
//! (`getCalendars`, `getCollations`, `getHourCycles`, `getTimeZones`, `getTextInfo`,
//! `getWeekInfo`). Option reading, subtag overrides and the class live in
//! `lib/ts/internal/intl/locale.ts`, which keeps the locale ID as a string.

use std::ffi::{CStr, CString};

use abi::Value;
use objects::{MethodDef, PyResult, Rt};

use super::locale::{
    calendar_to_bcp47, canonicalize_locale_id, collation_to_bcp47, drop_true_values, is_structurally_valid, is_unicode_type,
    language_tag_for_locale_id, locale_id_for_language_tag,
};
use super::{arg, c_string, flag, int, ints, latin1, natives, rust, str_value, strings};

pub(super) static FUNCTIONS: &[MethodDef] = natives! {
    "localeInitialize" => initialize(tag);
    "localeCanonicalize" => canonicalize(locale_id);
    "localeSetKeyword" => set_keyword(locale_id, key, value);
    "localeKeyword" => keyword(locale_id, key, boolean);
    "localeToString" => to_string(locale_id, extensions);
    "localeBaseName" => base_name(locale_id);
    "localeMaximize" => maximize(locale_id, extensions);
    "localeMinimize" => minimize(locale_id, extensions);
    "localeSubtag" => subtag(locale_id, which);
    "localeCalendars" => calendars(locale_id);
    "localeCollations" => collations(locale_id);
    "localeHourCycle" => hour_cycle(locale_id);
    "localeTimeZones" => time_zones(region);
    "localeTextDirection" => text_direction(locale_id);
    "localeWeekInfo" => week_info(locale_id);
};

// ---------------------------------------------------------------------------------------
// Locale ID helpers.
// ---------------------------------------------------------------------------------------

/// A locale ID from ICU's `char` output (ASCII; NUL-free by construction).
fn id_of(bytes: Vec<u8>) -> Option<CString> {
    CString::new(bytes).ok()
}

/// `uloc_getBaseName`: the ID without its keywords.
fn base_name_id(locale_id: &CStr) -> Option<CString> {
    let bytes = icu::fill_bytes(|buffer, capacity, status| {
        // SAFETY: NUL-terminated ID; ICU writes at most `capacity` bytes.
        unsafe { icu::uloc_getBaseName(locale_id.as_ptr(), buffer, capacity, status) }
    })
    .ok()?;
    id_of(bytes)
}

/// `IntlLocale::baseName`: the BCP 47 tag of the base name.
fn base_name_tag(locale_id: &CStr) -> Option<String> {
    language_tag_for_locale_id(&base_name_id(locale_id)?)
}

/// `uloc_setKeywordValue` on a copy of `locale_id` (`LocaleIDBuilder::setKeywordValue`),
/// growing the buffer once to the length ICU asks for.
fn with_keyword(locale_id: &CStr, key: &CStr, value: &CStr) -> Option<CString> {
    let source = locale_id.to_bytes();
    let mut capacity = source.len() + 1;
    for _ in 0..2 {
        let mut buffer = vec![0u8; capacity];
        buffer[..source.len()].copy_from_slice(source);
        let mut status = icu::U_ZERO_ERROR;
        // SAFETY: `buffer` holds the NUL-terminated ID within `capacity` bytes; the key and
        // value are NUL-terminated; ICU writes at most `capacity` bytes.
        let length = unsafe {
            icu::uloc_setKeywordValue(key.as_ptr(), value.as_ptr(), buffer.as_mut_ptr().cast(), capacity as i32, &raw mut status)
        };
        if status == icu::U_BUFFER_OVERFLOW_ERROR {
            capacity = length.max(0) as usize + 1;
            continue;
        }
        if icu::failure(status) {
            return None;
        }
        let end = buffer.iter().position(|&byte| byte == 0).unwrap_or(buffer.len()).min(length.max(0) as usize);
        buffer.truncate(end);
        return id_of(buffer);
    }
    None
}

/// `buildLocaleIDWithUnicodeKeywords`: the base name with only the multi-character keywords
/// (Unicode and transform extensions) of `locale_id`, which `uloc_toLanguageTag` can print.
fn unicode_keywords_only(locale_id: &CStr) -> CString {
    let mut result = base_name_id(locale_id).unwrap_or_default();
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: NUL-terminated ID; ICU writes the status.
    let keywords = unsafe { icu::uloc_openKeywords(locale_id.as_ptr(), &raw mut status) };
    // SAFETY: the enumeration (or null) is handed over and closed.
    let keywords = unsafe { icu::take_strings(keywords) };
    if icu::failure(status) {
        return result;
    }
    for key in keywords.unwrap_or_default() {
        if key.len() <= 1 {
            continue;
        }
        let Ok(key) = CString::new(key) else { continue };
        let value = icu::fill_bytes(|buffer, capacity, status| {
            // SAFETY: NUL-terminated ID and keyword; ICU writes at most `capacity` bytes.
            unsafe { icu::uloc_getKeywordValue(locale_id.as_ptr(), key.as_ptr(), buffer, capacity, status) }
        });
        let Some(value) = value.ok().and_then(id_of) else { continue };
        if let Some(next) = with_keyword(&result, &key, &value) {
            result = next;
        }
    }
    result
}

/// `IntlLocale::toString`: the tag of the ID; when ICU cannot print it (non-Unicode
/// keywords), the tag of its Unicode keywords (or the base name) plus the original tag's
/// other extensions.
fn tag_of(locale_id: &CStr, extensions: &str) -> String {
    if let Some(tag) = language_tag_for_locale_id(locale_id) {
        return tag;
    }
    let mut tag = language_tag_for_locale_id(&unicode_keywords_only(locale_id))
        .or_else(|| base_name_tag(locale_id))
        .unwrap_or_default();
    tag.push_str(extensions);
    tag
}

/// `IntlLocale::maximal` / `minimal`: adds or removes likely subtags of the base name only,
/// then puts the keywords back.
fn likely(locale_id: &CStr, extensions: &str, maximize: bool) -> String {
    let Some(base) = base_name_id(locale_id) else {
        return tag_of(locale_id, extensions);
    };
    let adjusted = icu::fill_bytes(|buffer, capacity, status| {
        // SAFETY: NUL-terminated ID; ICU writes at most `capacity` bytes.
        unsafe {
            if maximize {
                icu::uloc_addLikelySubtags(base.as_ptr(), buffer, capacity, status)
            } else {
                icu::uloc_minimizeSubtags(base.as_ptr(), buffer, capacity, status)
            }
        }
    });
    let Some(adjusted) = adjusted.ok().and_then(id_of) else {
        return tag_of(locale_id, extensions);
    };
    if adjusted.as_bytes() == base.as_bytes() {
        return tag_of(locale_id, extensions);
    }
    let id = locale_id.to_bytes();
    let Some(separator) = id.iter().position(|&byte| byte == b'@') else {
        return language_tag_for_locale_id(&adjusted).unwrap_or_else(|| tag_of(locale_id, extensions));
    };
    let mut merged = adjusted.as_bytes().to_vec();
    merged.extend_from_slice(&id[separator..]);
    let Some(merged) = id_of(merged) else {
        return tag_of(locale_id, extensions);
    };
    if let Some(tag) = language_tag_for_locale_id(&merged) {
        return tag;
    }
    let mut tag = language_tag_for_locale_id(&unicode_keywords_only(&merged))
        .or_else(|| language_tag_for_locale_id(&adjusted))
        .or_else(|| base_name_tag(locale_id))
        .unwrap_or_default();
    tag.push_str(extensions);
    tag
}

/// An optional string result.
fn optional(rt: &mut Rt, text: Option<&str>) -> PyResult<Value> {
    match text {
        Some(text) => str_value(rt, text),
        None => Ok(Value::UNDEFINED),
    }
}

// ---------------------------------------------------------------------------------------
// Building the locale ID.
// ---------------------------------------------------------------------------------------

/// `localeInitialize(tag)`: the ICU locale ID of a structurally valid tag ICU parses whole
/// (`LocaleIDBuilder::initialize`), or `undefined`.
fn initialize(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let tag = rust(rt, arg(args, 0))?;
    if !tag.is_ascii() || !is_structurally_valid(&tag) {
        return Ok(Value::UNDEFINED);
    }
    let id = locale_id_for_language_tag(&tag);
    optional(rt, id.as_ref().and_then(|id| id.to_str().ok()))
}

/// `localeCanonicalize(localeID)`: `uloc_canonicalize` with JSC's Unicode-extension cleanup
/// (`LocaleIDBuilder::canonicalize` / `toCanonical`), or `undefined`.
fn canonicalize(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = c_string(rt, arg(args, 0))?;
    let canonical = canonicalize_locale_id(&id).map(|canonical| drop_true_values(&canonical.to_string_lossy()));
    optional(rt, canonical.as_deref())
}

/// `localeSetKeyword(localeID, key, value)`: the ID with the ICU keyword set, or `undefined`
/// when ICU rejects it.
fn set_keyword(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = c_string(rt, arg(args, 0))?;
    let key = c_string(rt, arg(args, 1))?;
    let value = c_string(rt, arg(args, 2))?;
    let result = with_keyword(&id, &key, &value);
    optional(rt, result.as_ref().and_then(|result| result.to_str().ok()))
}

/// `localeKeyword(localeID, key, boolean)` (`IntlLocale::keywordValue`): the raw ICU value
/// when `boolean`; otherwise its BCP 47 type (`""` for `true`), or `undefined` when ICU has
/// none.
fn keyword(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = c_string(rt, arg(args, 0))?;
    let key = c_string(rt, arg(args, 1))?;
    let boolean = flag(arg(args, 2));
    let raw = icu::fill_bytes(|buffer, capacity, status| {
        // SAFETY: NUL-terminated ID and keyword; ICU writes at most `capacity` bytes.
        unsafe { icu::uloc_getKeywordValue(id.as_ptr(), key.as_ptr(), buffer, capacity, status) }
    })
    .unwrap_or_default();
    if boolean {
        return latin1(rt, &raw);
    }
    let Some(raw) = id_of(raw) else {
        return Ok(Value::UNDEFINED);
    };
    // SAFETY: NUL-terminated keyword and value; ICU returns a static string or null.
    let value = unsafe { icu::uloc_toUnicodeLocaleType(key.as_ptr(), raw.as_ptr()) };
    if value.is_null() {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: a non-null NUL-terminated static string.
    let value = unsafe { CStr::from_ptr(value) }.to_bytes();
    let value: &[u8] = if value == b"true" { &[] } else { value };
    latin1(rt, value)
}

// ---------------------------------------------------------------------------------------
// Tags.
// ---------------------------------------------------------------------------------------

/// `localeToString(localeID, extensions)` (`IntlLocale::toString`).
fn to_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = c_string(rt, arg(args, 0))?;
    let extensions = rust(rt, arg(args, 1))?;
    let tag = tag_of(&id, &extensions);
    str_value(rt, &tag)
}

/// `localeBaseName(localeID)` (`IntlLocale::baseName`), or `undefined` when ICU cannot print
/// it.
fn base_name(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = c_string(rt, arg(args, 0))?;
    let tag = base_name_tag(&id);
    optional(rt, tag.as_deref())
}

/// `localeMaximize(localeID, extensions)` (`IntlLocale::maximal`).
fn maximize(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = c_string(rt, arg(args, 0))?;
    let extensions = rust(rt, arg(args, 1))?;
    let tag = likely(&id, &extensions, true);
    str_value(rt, &tag)
}

/// `localeMinimize(localeID, extensions)` (`IntlLocale::minimal`).
fn minimize(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = c_string(rt, arg(args, 0))?;
    let extensions = rust(rt, arg(args, 1))?;
    let tag = likely(&id, &extensions, false);
    str_value(rt, &tag)
}

/// `localeSubtag(localeID, which)`: 0 the language (`und` when empty), 1 the script, 2 the
/// region, as ICU reads them from the ID (`""` when absent).
fn subtag(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = c_string(rt, arg(args, 0))?;
    let which = int(rt, arg(args, 1))?;
    let bytes = icu::fill_bytes(|buffer, capacity, status| {
        // SAFETY: NUL-terminated ID; ICU writes at most `capacity` bytes.
        unsafe {
            match which {
                0 => icu::uloc_getLanguage(id.as_ptr(), buffer, capacity, status),
                1 => icu::uloc_getScript(id.as_ptr(), buffer, capacity, status),
                _ => icu::uloc_getCountry(id.as_ptr(), buffer, capacity, status),
            }
        }
    })
    .unwrap_or_default();
    if which == 0 && bytes.is_empty() {
        return latin1(rt, b"und");
    }
    latin1(rt, &bytes)
}

// ---------------------------------------------------------------------------------------
// Locale info.
// ---------------------------------------------------------------------------------------

/// `localeCalendars(localeID)`: the commonly used calendars in BCP 47 form, those that are
/// not Unicode `type`s skipped (`IntlLocale::calendars`), or `undefined` when ICU fails.
fn calendars(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = c_string(rt, arg(args, 0))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: static keyword, NUL-terminated ID; ICU writes the status.
    let values = unsafe { icu::ucal_getKeywordValuesForLocale(c"calendar".as_ptr(), id.as_ptr(), 1, &raw mut status) };
    // SAFETY: the enumeration (or null) is handed over and closed.
    let values = unsafe { icu::take_strings(values) };
    let (false, Ok(values)) = (icu::failure(status), values) else {
        return Ok(Value::UNDEFINED);
    };
    let out: Vec<&str> = values.iter().map(|value| calendar_to_bcp47(value)).filter(|value| is_unicode_type(value)).collect();
    strings(rt, &out)
}

/// `localeCollations(localeID)`: the commonly used collations in BCP 47 form, without
/// `standard` and `search`, sorted (`IntlLocale::collations`), or `undefined` when ICU fails.
fn collations(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = c_string(rt, arg(args, 0))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: static keyword, NUL-terminated ID; ICU writes the status.
    let values = unsafe { icu::ucol_getKeywordValuesForLocale(c"collation".as_ptr(), id.as_ptr(), 1, &raw mut status) };
    // SAFETY: the enumeration (or null) is handed over and closed.
    let values = unsafe { icu::take_strings(values) };
    let (false, Ok(values)) = (icu::failure(status), values) else {
        return Ok(Value::UNDEFINED);
    };
    let mut out: Vec<&str> = values
        .iter()
        .filter(|value| *value != "standard" && *value != "search")
        .map(|value| collation_to_bcp47(value))
        .collect();
    out.sort_unstable();
    strings(rt, &out)
}

/// `localeHourCycle(localeID)`: the hour cycle of the locale's `j` pattern (`"h11"` …
/// `"h24"`, `""` when the pattern has no hour), or `undefined` when ICU fails
/// (`IntlLocale::hourCycles`).
fn hour_cycle(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = c_string(rt, arg(args, 0))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: NUL-terminated ID; ICU writes the status.
    let generator = unsafe { icu::udatpg_open(id.as_ptr(), &raw mut status) };
    // SAFETY: the generator (or null) is owned here and closed by `Owned`.
    let generator = unsafe { icu::Owned::new(generator, icu::udatpg_close) };
    if icu::failure(status) || generator.is_null() {
        return Ok(Value::UNDEFINED);
    }
    let skeleton = [u16::from(b'j')];
    let pattern = icu::fill_u16(|buffer, capacity, status| {
        // SAFETY: a live generator; the one-unit skeleton is live for the call; ICU writes at
        // most `capacity` units.
        unsafe {
            icu::udatpg_getBestPatternWithOptions(
                generator.get(),
                skeleton.as_ptr(),
                1,
                icu::UDATPG_MATCH_HOUR_FIELD_LENGTH,
                buffer,
                capacity,
                status,
            )
        }
    });
    let Ok(pattern) = pattern else {
        return Ok(Value::UNDEFINED);
    };
    str_value(rt, hour_cycle_of(&pattern))
}

/// `IntlDateTimeFormat::hourCycleFromPattern`: the cycle of the first hour symbol outside
/// quoted literal text.
fn hour_cycle_of(pattern: &[u16]) -> &'static str {
    let mut index = 0;
    while index < pattern.len() {
        match pattern[index] {
            0x27 => {
                // `skipLiteralText`: to the closing quote, or the end.
                index += 1;
                while index < pattern.len() && pattern[index] != 0x27 {
                    index += 1;
                }
            }
            0x4B => return "h11",
            0x68 => return "h12",
            0x48 => return "h23",
            0x6B => return "h24",
            _ => {}
        }
        index += 1;
    }
    ""
}

/// `localeTimeZones(region)`: the canonical time zones of a region, sorted
/// (`IntlLocale::timeZones`), or `undefined` when ICU fails.
fn time_zones(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let region = c_string(rt, arg(args, 0))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: NUL-terminated region, no offset filter; ICU writes the status.
    let zones = unsafe {
        icu::ucal_openTimeZoneIDEnumeration(icu::UCAL_ZONE_TYPE_CANONICAL, region.as_ptr(), core::ptr::null(), &raw mut status)
    };
    // SAFETY: the enumeration (or null) is handed over and closed.
    let zones = unsafe { icu::take_strings(zones) };
    let (false, Ok(mut zones)) = (icu::failure(status), zones) else {
        return Ok(Value::UNDEFINED);
    };
    zones.sort_unstable();
    strings(rt, &zones)
}

/// `localeTextDirection(localeID)`: `"ltr"`, `"rtl"`, `"ttb"` or `"btt"`
/// (`IntlLocale::textInfo`), or `undefined` when ICU fails.
fn text_direction(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = c_string(rt, arg(args, 0))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: NUL-terminated ID; ICU writes the status.
    let layout = unsafe { icu::uloc_getCharacterOrientation(id.as_ptr(), &raw mut status) };
    if icu::failure(status) {
        return Ok(Value::UNDEFINED);
    }
    let direction = match layout {
        icu::ULOC_LAYOUT_RTL => "rtl",
        icu::ULOC_LAYOUT_TTB => "ttb",
        icu::ULOC_LAYOUT_BTT => "btt",
        _ => "ltr",
    };
    str_value(rt, direction)
}

/// `localeWeekInfo(localeID)`: `[firstDay, …weekend]` with Monday-based day numbers (1 is
/// Monday, 7 Sunday) from the locale's calendar (`IntlLocale::weekInfo`), or `undefined` when
/// ICU fails.
fn week_info(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = c_string(rt, arg(args, 0))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: no zone (the default), NUL-terminated ID; ICU writes the status.
    let calendar = unsafe { icu::ucal_open(core::ptr::null(), 0, id.as_ptr(), icu::UCAL_DEFAULT, &raw mut status) };
    // SAFETY: the calendar (or null) is owned here and closed by `Owned`.
    let calendar = unsafe { icu::Owned::new(calendar, icu::ucal_close) };
    if icu::failure(status) || calendar.is_null() {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: a live calendar.
    let first = unsafe { icu::ucal_getAttribute(calendar.get(), icu::UCAL_FIRST_DAY_OF_WEEK) };
    let mut out = vec![if first == icu::UCAL_SUNDAY { 7 } else { first - 1 }];
    for day in 1..=7 {
        let ucal_day = if day == 7 { icu::UCAL_SUNDAY } else { day + 1 };
        // SAFETY: a live calendar; ICU writes the status.
        let kind = unsafe { icu::ucal_getDayOfWeekType(calendar.get(), ucal_day, &raw mut status) };
        if icu::failure(status) {
            return Ok(Value::UNDEFINED);
        }
        if kind != icu::UCAL_WEEKDAY && kind != icu::UCAL_WEEKEND_ONSET {
            out.push(day);
        }
    }
    ints(rt, &out)
}
