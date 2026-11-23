//! `Intl.DisplayNames`'s ICU operations, as JSC's `IntlDisplayNames.cpp` performs them: the
//! `ULocaleDisplayNames` for languages, regions, scripts and calendars (dialect or standard
//! names, standalone capitalization, full or short length, no ICU substitutes), the codes'
//! canonical forms (`CanonicalCodeForDisplayNames`), currency names from `ucurr_getName`,
//! and date-time field names from the shared pattern generator. Option reading and the class
//! live in `lib/ts/internal/intl/display-names.ts`.

use abi::Value;
use objects::{MethodDef, PyResult, Rt};

use super::locale::{
    canonicalize_unicode_locale_id, is_language_id, is_region_subtag, is_script_subtag, is_unicode_type,
};
use super::{arg, c_string, flag, int, natives, object, rust, str_value, string, text, wrap};

pub(super) static FUNCTIONS: &[MethodDef] = natives! {
    "displayNamesOpen" => open(locale, standard_names, long);
    "displayNamesCanonicalCode" => canonical_code(kind, code);
    "displayNamesOf" => of(display_names, kind, code);
    "displayNamesCurrency" => currency(locale, code, style);
    "displayNamesDateTimeField" => date_time_field(locale, field, width);
};

/// `displayNamesOpen(locale, standardNames, long)`: the `ULocaleDisplayNames` JSC opens, or
/// `undefined` when ICU fails.
fn open(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let locale = c_string(rt, arg(args, 0))?;
    let standard_names = flag(arg(args, 1));
    let long = flag(arg(args, 2));
    let mut contexts = [
        if standard_names { icu::UDISPCTX_STANDARD_NAMES } else { icu::UDISPCTX_DIALECT_NAMES },
        icu::UDISPCTX_CAPITALIZATION_FOR_STANDALONE,
        if long { icu::UDISPCTX_LENGTH_FULL } else { icu::UDISPCTX_LENGTH_SHORT },
        icu::UDISPCTX_NO_SUBSTITUTE,
    ];
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: NUL-terminated locale; `contexts` holds the four contexts passed; ICU writes the
    // status.
    let names =
        unsafe { icu::uldn_openForContext(locale.as_ptr(), contexts.as_mut_ptr(), contexts.len() as i32, &raw mut status) };
    if icu::failure(status) {
        // SAFETY: ICU returns null or an object owned here, closed at once.
        drop(unsafe { icu::Owned::new(names, icu::uldn_close) });
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: a fresh display-names object owned by no one else (or null).
    unsafe { wrap(rt, names) }
}

/// `displayNamesCanonicalCode(kind, code)`: the canonical code of a well-formed `code` for
/// `kind` 0 language (`CanonicalizeUnicodeLocaleId`, `""` when ICU cannot), 1 region (upper
/// case), 2 script (title case) or 3 calendar (lower case, as an ICU calendar keyword); `false`
/// when `code` is not well-formed for the type.
fn canonical_code(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let kind = int(rt, arg(args, 0))?;
    let code = rust(rt, arg(args, 1))?;
    let canonical = match kind {
        0 => {
            if !code.is_ascii() || !is_language_id(&code) {
                return Ok(Value::FALSE);
            }
            canonicalize_unicode_locale_id(&code).unwrap_or_default()
        }
        1 => {
            if !is_region_subtag(&code) {
                return Ok(Value::FALSE);
            }
            code.to_ascii_uppercase()
        }
        2 => {
            if !is_script_subtag(&code) {
                return Ok(Value::FALSE);
            }
            let mut canonical = code.to_ascii_lowercase();
            canonical[..1].make_ascii_uppercase();
            canonical
        }
        _ => {
            if !is_unicode_type(&code) {
                return Ok(Value::FALSE);
            }
            match code.to_ascii_lowercase().as_str() {
                "gregory" => "gregorian".to_owned(),
                "ethioaa" => "ethiopic-amete-alem".to_owned(),
                other => other.to_owned(),
            }
        }
    };
    str_value(rt, &canonical)
}

/// `displayNamesOf(displayNames, kind, canonicalCode)`: the display name of a canonical code
/// of `kind` (0 language, 1 region, 2 script, 3 calendar); `null` when ICU has no name
/// (`U_ILLEGAL_ARGUMENT_ERROR`), `undefined` when it fails otherwise.
fn of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let names = object::<icu::ULocaleDisplayNames>(rt, arg(args, 0))?;
    let kind = int(rt, arg(args, 1))?;
    let code = c_string(rt, arg(args, 2))?;
    let result = icu::fill_u16(|buffer, capacity, status| {
        // SAFETY: a live display-names object; NUL-terminated code (and static key); ICU
        // writes at most `capacity` units.
        unsafe {
            match kind {
                0 => icu::uldn_localeDisplayName(names, code.as_ptr(), buffer, capacity, status),
                1 => icu::uldn_regionDisplayName(names, code.as_ptr(), buffer, capacity, status),
                2 => icu::uldn_scriptDisplayName(names, code.as_ptr(), buffer, capacity, status),
                _ => icu::uldn_keyValueDisplayName(names, c"calendar".as_ptr(), code.as_ptr(), buffer, capacity, status),
            }
        }
    });
    match result {
        Ok(units) => string(rt, &units),
        Err(icu::U_ILLEGAL_ARGUMENT_ERROR) => Ok(Value::NONE),
        Err(_) => Ok(Value::UNDEFINED),
    }
}

/// `displayNamesCurrency(locale, code, style)`: `ucurr_getName` of an upper-case currency
/// code in `style` (`UCURR_*_NAME`); `null` when ICU has no name for it (it answers the code
/// itself with `U_USING_DEFAULT_WARNING`), `undefined` when it fails.
fn currency(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let locale = c_string(rt, arg(args, 0))?;
    let code = text(rt, arg(args, 1))?;
    let style = int(rt, arg(args, 2))?;
    let mut currency = [0u16; 4];
    for (slot, unit) in currency.iter_mut().zip(code.iter().take(3)) {
        *slot = *unit;
    }
    let mut is_choice_format: icu::UBool = 0;
    let mut length = 0;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: a NUL-terminated three-unit code and locale; ICU writes the flag, length and
    // status and returns static text (or `currency` itself).
    let name = unsafe {
        icu::ucurr_getName(currency.as_ptr(), locale.as_ptr(), style, &raw mut is_choice_format, &raw mut length, &raw mut status)
    };
    if icu::failure(status) || name.is_null() {
        return Ok(Value::UNDEFINED);
    }
    if status == icu::U_USING_DEFAULT_WARNING && core::ptr::eq(name, currency.as_ptr()) {
        return Ok(Value::NONE);
    }
    // SAFETY: ICU's result holds `length` units (static data, or `currency`, live here).
    let units = unsafe { core::slice::from_raw_parts(name, length.max(0) as usize) }.to_vec();
    string(rt, &units)
}

/// `displayNamesDateTimeField(locale, field, width)` (`IntlCache::getFieldDisplayName`): the
/// display name of a `UDATPG_*_FIELD` at a `UDATPG_*` width, or `undefined` when ICU fails.
fn date_time_field(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let locale = c_string(rt, arg(args, 0))?;
    let field = int(rt, arg(args, 1))?;
    let width = int(rt, arg(args, 2))?;
    let name = super::date_time_format::with_generator(&locale, |generator| {
        icu::fill_u16(|buffer, capacity, status| {
            // SAFETY: a live generator; ICU writes at most `capacity` units.
            unsafe { icu::udatpg_getFieldDisplayName(generator, field, width, buffer, capacity, status) }
        })
        .ok()
    });
    match name {
        Some(units) => string(rt, &units),
        None => Ok(Value::UNDEFINED),
    }
}
