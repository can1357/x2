//! `String.prototype.toLocaleUpperCase` / `toLocaleLowerCase` (JSC's `toLocaleCase` in
//! `StringPrototype.cpp`): `internal:intl/case` picks the locale (`az`, `el`, `lt` or `tr`,
//! the languages with language-sensitive case mappings) and `u_strToUpper` /
//! `u_strToLower` map the text for it; any other locale gets the root conversion, which is
//! `String.prototype.toUpperCase` / `toLowerCase`.

use std::ffi::CStr;

use abi::Value;
use objects::{PyResult, Rt};

use super::{c_string, string, text};
use crate::js_runtime::type_error;

/// `toLocaleCase` after its `ToString` step, for a `locales` argument that is not
/// `undefined` (without one the locale is the default, `en-US`, which takes the root
/// conversion, so the caller does that without reaching here): canonicalizes `locales`,
/// picks the case-mapping locale and maps `text` (a string) with ICU, or with the root
/// conversion when no language-sensitive mapping applies. Either way an unchanged text is
/// returned as the same string.
///
/// # Errors
/// What canonicalizing `locales` throws, and a `TypeError` named after the ICU status when
/// the mapping fails.
pub(crate) fn to_locale_case(rt: &mut Rt, text_value: Value, locales: Value, upper: bool) -> PyResult<Value> {
    let (locale, text_value) = abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, text_value);
        let locale = super::call_export(rt, "internal:intl/case", "caseMappingLocale", &[locales])?;
        PyResult::Ok((locale, roots[0]))
    })?;
    if locale.is_undefined() {
        let convert = if upper { crate::js_runtime::protos::string_upper } else { crate::js_runtime::protos::string_lower };
        return convert(rt, Value::UNDEFINED, &[text_value]);
    }
    let locale = c_string(rt, locale)?;
    let units = text(rt, text_value)?;
    let length = i32::try_from(units.len()).unwrap_or(i32::MAX);
    let convert = if upper { icu::u_strToUpper } else { icu::u_strToLower };
    let mapped = icu::fill_u16(|buffer, capacity, status| {
        // SAFETY: `buffer` holds `capacity` units; the source and the NUL-terminated locale
        // outlive the call; ICU writes the status.
        unsafe { convert(buffer, capacity, units.as_ptr(), length, locale.as_ptr(), status) }
    });
    match mapped {
        Ok(mapped) if mapped == units => Ok(text_value),
        Ok(mapped) => string(rt, &mapped),
        Err(code) => Err(type_error(rt, error_name(code))),
    }
}

/// ICU's name for a status code (`u_errorName`), JSC's message when a mapping fails.
fn error_name(code: icu::UErrorCode) -> String {
    // SAFETY: `u_errorName` returns a static NUL-terminated string for any code.
    let name = unsafe { CStr::from_ptr(icu::u_errorName(code)) };
    name.to_string_lossy().into_owned()
}
