//! `Intl.PluralRules` (JSC's `IntlPluralRules`): `UPluralRules` and the keyword selection JSC
//! performs on numbers formatted by the instance's own `UNumberFormatter` /
//! `UNumberRangeFormatter` (opened through `numberFormatOpen` / `numberFormatRangeOpen`), so
//! the digit options take part in the selection.

use abi::Value;
use objects::{MethodDef, PyResult, Rt};

use super::number_format::{Operand, formatted_number, formatted_range};
use super::{arg, c_string, filled, flag, natives, object, strings, wrap};

pub(super) static FUNCTIONS: &[MethodDef] = natives! {
    "pluralRulesOpen" => open(locale, ordinal);
    "pluralRulesSelect" => select(rules, formatter, value);
    "pluralRulesSelectRange" => select_range(rules, formatter, start, end);
    "pluralRulesKeywords" => keywords(rules);
};

/// `pluralRulesOpen(locale, ordinal)`: `uplrules_openForType`, or `undefined`.
fn open(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let locale = c_string(rt, arg(args, 0))?;
    let kind = if flag(arg(args, 1)) { icu::UPLURAL_TYPE_ORDINAL } else { icu::UPLURAL_TYPE_CARDINAL };
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: NUL-terminated locale; ICU writes the status.
    let pointer = unsafe { icu::uplrules_openForType(locale.as_ptr(), kind, &raw mut status) };
    // SAFETY: ICU hands over fresh rules (or null); `Owned` closes them on failure.
    let owned = unsafe { icu::Owned::new(pointer, icu::uplrules_close) };
    if icu::failure(status) || owned.is_null() {
        return Ok(Value::UNDEFINED);
    }
    let pointer = owned.get();
    core::mem::forget(owned);
    // SAFETY: live rules owned by no one else now that `owned` is forgotten.
    unsafe { wrap::<icu::UPluralRules>(rt, pointer) }
}

/// `pluralRulesSelect(rules, formatter, value)`: the keyword of `value` as `formatter`
/// formats it (`uplrules_selectFormatted`), or `undefined` when ICU fails.
fn select(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let rules = object::<icu::UPluralRules>(rt, arg(args, 0))?;
    let formatter = object::<icu::UNumberFormatter>(rt, arg(args, 1))?;
    let operand = Operand::from_value(rt, arg(args, 2))?;
    let Some(result) = formatted_number(formatter, &operand) else {
        return Ok(Value::UNDEFINED);
    };
    let keyword = icu::fill_u16(|buffer, capacity, status| {
        // SAFETY: live rules and result; `fill_u16` passes a buffer of the given capacity.
        unsafe { icu::uplrules_selectFormatted(rules, result.get(), buffer, capacity, status) }
    });
    filled(rt, keyword)
}

/// `pluralRulesSelectRange(rules, formatter, start, end)`: the keyword of the range as the
/// range formatter formats it (`uplrules_selectForRange`), or `undefined` when ICU fails.
fn select_range(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let rules = object::<icu::UPluralRules>(rt, arg(args, 0))?;
    let formatter = object::<icu::UNumberRangeFormatter>(rt, arg(args, 1))?;
    let start = Operand::from_value(rt, arg(args, 2))?;
    let end = Operand::from_value(rt, arg(args, 3))?;
    let Some(result) = formatted_range(formatter, &start, &end) else {
        return Ok(Value::UNDEFINED);
    };
    let keyword = icu::fill_u16(|buffer, capacity, status| {
        // SAFETY: live rules and range result; `fill_u16` passes a buffer of the given capacity.
        unsafe { icu::uplrules_selectForRange(rules, result.get(), buffer, capacity, status) }
    });
    filled(rt, keyword)
}

/// `pluralRulesKeywords(rules)`: the rules' keywords (`uplrules_getKeywords`), in ICU's order.
fn keywords(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let rules = object::<icu::UPluralRules>(rt, arg(args, 0))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: live rules; ICU writes the status.
    let enumeration = unsafe { icu::uplrules_getKeywords(rules, &raw mut status) };
    // SAFETY: the enumeration (or null) is handed over and closed by `take_strings`.
    let words = unsafe { icu::take_strings(enumeration) };
    if icu::failure(status) {
        return Ok(Value::UNDEFINED);
    }
    match words {
        Ok(words) => strings(rt, &words),
        Err(_) => Ok(Value::UNDEFINED),
    }
}
