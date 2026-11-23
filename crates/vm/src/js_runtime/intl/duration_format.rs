//! `Intl.DurationFormat` (JSC's `IntlDurationFormat`): the locale's time separator, read
//! from the `NumberElements` resource bundle as JSC's `retrieveSeparator` reads it. The units
//! are formatted with the `numberFormat*` natives and joined with the `listFormat*` natives.

use abi::Value;
use objects::{MethodDef, PyResult, Rt};

use super::{arg, c_string, natives, string};

pub(super) static FUNCTIONS: &[MethodDef] = natives! {
    "durationFormatSeparator" => separator(locale, numbering_system);
};

/// The resource bundle `key` inside `parent` (`ures_getByKey`), owned; `None` on failure.
fn bundle_at(parent: *const icu::UResourceBundle, key: &core::ffi::CStr) -> Option<icu::Owned<icu::UResourceBundle>> {
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: a live bundle and NUL-terminated key; a null fill-in asks for a fresh bundle.
    let pointer = unsafe { icu::ures_getByKey(parent, key.as_ptr(), core::ptr::null_mut(), &raw mut status) };
    // SAFETY: ICU hands over a fresh bundle (or null), closed by `Owned`.
    let owned = unsafe { icu::Owned::new(pointer, icu::ures_close) };
    if icu::failure(status) || owned.is_null() {
        return None;
    }
    Some(owned)
}

/// The `timeSeparator` symbol of `numbering_system` for `locale` (JSC's `retrieveSeparator`).
fn time_separator(locale: &core::ffi::CStr, numbering_system: &core::ffi::CStr) -> Option<Vec<u16>> {
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: a null package names ICU's data; NUL-terminated locale; ICU writes the status.
    let pointer = unsafe { icu::ures_open(core::ptr::null(), locale.as_ptr(), &raw mut status) };
    // SAFETY: ICU hands over a fresh bundle (or null), closed by `Owned`.
    let bundle = unsafe { icu::Owned::new(pointer, icu::ures_close) };
    if icu::failure(status) || bundle.is_null() {
        return None;
    }
    let elements = bundle_at(bundle.get(), c"NumberElements")?;
    let system = bundle_at(elements.get(), numbering_system)?;
    let symbols = bundle_at(system.get(), c"symbols")?;
    let mut length = 0;
    // SAFETY: a live bundle and static key; ICU writes the length and status.
    let data = unsafe { icu::ures_getStringByKey(symbols.get(), c"timeSeparator".as_ptr(), &raw mut length, &raw mut status) };
    if icu::failure(status) || data.is_null() {
        return None;
    }
    // SAFETY: ICU returns `length` valid units of resource data, alive for the process.
    Some(unsafe { core::slice::from_raw_parts(data, usize::try_from(length).unwrap_or(0)) }.to_vec())
}

/// `durationFormatSeparator(locale, numberingSystem)`: the time separator, `:` when the
/// locale data has none.
fn separator(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let locale = c_string(rt, arg(args, 0))?;
    let numbering_system = c_string(rt, arg(args, 1))?;
    match time_separator(&locale, &numbering_system) {
        Some(units) => string(rt, &units),
        None => string(rt, &[u16::from(b':')]),
    }
}
