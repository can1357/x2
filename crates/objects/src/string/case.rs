use core::mem::MaybeUninit;

use abi::Value;

use crate::{PyResult, Rt};

use super::{Builder, Str, code_points, len, receiver};
use crate::Gc;

#[derive(Clone, Copy)]
enum Conversion {
    Lower,
    Upper,
    Title,
    Capitalize,
    Swap,
    Fold,
}

fn final_sigma(text: Gc<Str>, position: usize) -> bool {
    let before = (0..position)
        .rev()
        .map(|index| text.point(index))
        .find(|&cp| !unicode::is_case_ignorable(cp));
    if !before.is_some_and(unicode::is_cased) {
        return false;
    }
    !(position + 1..len(text))
        .map(|index| text.point(index))
        .find(|&cp| !unicode::is_case_ignorable(cp))
        .is_some_and(unicode::is_cased)
}

/// The full lowercase mapping of a Latin-1 code point, which is always one Latin-1 code
/// point.
const fn latin1_lower(unit: u8) -> u8 {
    match unit {
        b'A'..=b'Z' | 0xC0..=0xD6 | 0xD8..=0xDE => unit + 0x20,
        _ => unit,
    }
}

/// The full uppercase mapping of a Latin-1 code point other than U+00B5, U+00DF and
/// U+00FF, whose mappings leave Latin-1 or have two code points.
const fn latin1_upper(unit: u8) -> u8 {
    match unit {
        b'a'..=b'z' | 0xE0..=0xF6 | 0xF8..=0xFE => unit - 0x20,
        _ => unit,
    }
}

/// Writes `map` of each unit of `units` to the same position of `output`.
#[inline(always)]
fn map_units(output: &mut [MaybeUninit<u8>], units: &[u8], map: impl Fn(u8) -> u8) {
    for (slot, &unit) in output.iter_mut().zip(units) {
        slot.write(map(unit));
    }
}

/// [`convert`] of an ASCII string, unit by unit into one exact-size allocation.
fn convert_ascii(rt: &mut Rt, units: &[u8], conversion: Conversion) -> PyResult<Value> {
    super::narrow_with(rt, units.len(), 127, |output| match conversion {
        Conversion::Lower | Conversion::Fold => {
            map_units(output, units, |unit| unit.to_ascii_lowercase());
        }
        Conversion::Upper => map_units(output, units, |unit| unit.to_ascii_uppercase()),
        Conversion::Swap => map_units(output, units, |unit| {
            if unit.is_ascii_alphabetic() {
                unit ^ 0x20
            } else {
                unit
            }
        }),
        Conversion::Capitalize => {
            map_units(output, units, |unit| unit.to_ascii_lowercase());
            output[0].write(units[0].to_ascii_uppercase());
        }
        Conversion::Title => {
            let mut previous_cased = false;
            for (slot, &unit) in output.iter_mut().zip(units) {
                slot.write(if previous_cased {
                    unit.to_ascii_lowercase()
                } else {
                    unit.to_ascii_uppercase()
                });
                previous_cased = unit.is_ascii_alphabetic();
            }
        }
    })
}

/// [`convert`] of a non-ASCII Latin-1 string whose result maps each unit to one Latin-1
/// unit (lower; upper and casefold without U+00B5, U+00DF or U+00FF), so it stays non-ASCII;
/// `None` for the other conversions.
fn convert_latin1(rt: &mut Rt, units: &[u8], conversion: Conversion) -> Option<PyResult<Value>> {
    let escapes = || {
        units.iter().fold(false, |found, &unit| {
            found | matches!(unit, 0xB5 | 0xDF | 0xFF)
        })
    };
    let lower = match conversion {
        Conversion::Lower => true,
        Conversion::Fold if !escapes() => true,
        Conversion::Upper if !escapes() => false,
        _ => return None,
    };
    Some(super::narrow_with(rt, units.len(), 255, |output| {
        if lower {
            map_units(output, units, latin1_lower);
        } else {
            map_units(output, units, latin1_upper);
        }
    }))
}

fn convert(rt: &mut Rt, this: Value, conversion: Conversion) -> PyResult<Value> {
    let text = receiver(this);
    if len(text) == 0 {
        return Ok(rt.shared.get_mut().consts.empty_str);
    }
    if let Some(units) = text.narrow() {
        if super::is_ascii(text) {
            return convert_ascii(rt, units, conversion);
        }
        if let Some(result) = convert_latin1(rt, units, conversion) {
            return result;
        }
    }
    let mut result = Builder::new();
    result.reserve(rt, len(text))?;
    let mut previous_cased = false;
    for (index, cp) in code_points(text).enumerate() {
        let action = match conversion {
            Conversion::Capitalize => {
                if index == 0 {
                    Conversion::Title
                } else {
                    Conversion::Lower
                }
            }
            Conversion::Title => {
                if previous_cased {
                    Conversion::Lower
                } else {
                    Conversion::Title
                }
            }
            Conversion::Swap if unicode::isupper(cp) => Conversion::Lower,
            Conversion::Swap if unicode::islower(cp) => Conversion::Upper,
            other => other,
        };
        if matches!(action, Conversion::Lower) && cp == 0x3A3 && final_sigma(text, index) {
            result.push(rt, 0x3C2)?;
        } else {
            let mapped = match action {
                Conversion::Lower => unicode::lower(cp),
                Conversion::Upper => unicode::upper(cp),
                Conversion::Title => unicode::title(cp),
                Conversion::Fold => unicode::casefold(cp),
                Conversion::Swap | Conversion::Capitalize => {
                    result.push(rt, cp)?;
                    continue;
                }
            };
            result.extend(rt, mapped.as_slice().iter().copied())?;
        }
        if matches!(conversion, Conversion::Title) {
            previous_cased = unicode::is_cased(cp);
        }
    }
    result.finish(rt)
}

macro_rules! conversion {
    ($name:ident, $kind:ident) => {
        #[doc = concat!("Apply the full Unicode ", stringify!($name), " mapping.")]
        pub(super) fn $name(rt: &mut Rt, this: Value) -> PyResult<Value> {
            convert(rt, this, Conversion::$kind)
        }
    };
}
conversion!(lower, Lower);
conversion!(upper, Upper);
conversion!(title, Title);
conversion!(capitalize, Capitalize);
conversion!(swapcase, Swap);
conversion!(casefold, Fold);

macro_rules! predicate {
    ($name:ident, $predicate:path, $ascii:pat) => {
        #[doc = concat!("Apply the nonempty string ", stringify!($name), " predicate.")]
        pub(super) fn $name(_rt: &mut Rt, this: Value) -> PyResult<Value> {
            let text = receiver(this);
            if super::is_ascii(text)
                && let Some(units) = text.narrow()
            {
                return Ok(Value::from_bool(
                    !units.is_empty() && units.iter().all(|&unit| matches!(unit, $ascii)),
                ));
            }
            Ok(Value::from_bool(
                len(text) != 0 && code_points(text).all($predicate),
            ))
        }
    };
}
predicate!(isalpha, unicode::isalpha, b'a'..=b'z' | b'A'..=b'Z');
predicate!(isalnum, unicode::isalnum, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9');
predicate!(isdecimal, unicode::isdecimal, b'0'..=b'9');
predicate!(isdigit, unicode::isdigit, b'0'..=b'9');
predicate!(isnumeric, unicode::isnumeric, b'0'..=b'9');
predicate!(isspace, unicode::isspace, b'\t'..=b'\r' | 0x1C..=b' ');

/// Return the cached all-ASCII predicate, including the empty string.
#[expect(
    clippy::unnecessary_wraps,
    reason = "Native method callbacks share the fallible PyResult ABI."
)]
pub(super) fn isascii(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(super::is_ascii(receiver(this))))
}
/// Require every code point to be printable; the empty string is printable.
#[expect(
    clippy::unnecessary_wraps,
    reason = "Native method callbacks share the fallible PyResult ABI."
)]
pub(super) fn isprintable(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    let text = receiver(this);
    if super::is_ascii(text)
        && let Some(units) = text.narrow()
    {
        return Ok(Value::from_bool(
            units.iter().all(|&unit| matches!(unit, b' '..=b'~')),
        ));
    }
    Ok(Value::from_bool(
        code_points(text).all(unicode::isprintable),
    ))
}

fn uniform_case(text: Gc<Str>, predicate: fn(u32) -> bool, lower: bool) -> bool {
    if super::is_ascii(text)
        && let Some(units) = text.narrow()
    {
        // ASCII letters are the only cased ASCII characters.
        let lowercase = units.iter().any(u8::is_ascii_lowercase);
        let uppercase = units.iter().any(u8::is_ascii_uppercase);
        return if lower {
            lowercase && !uppercase
        } else {
            uppercase && !lowercase
        };
    }
    let mut cased = false;
    for cp in code_points(text) {
        if unicode::is_cased(cp) {
            if !predicate(cp) {
                return false;
            }
            cased = true;
        }
    }
    cased
}
/// Require at least one cased character and no non-lowercase cased characters.
#[expect(
    clippy::unnecessary_wraps,
    reason = "Native method callbacks share the fallible PyResult ABI."
)]
pub(super) fn islower(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(uniform_case(
        receiver(this),
        unicode::islower,
        true,
    )))
}
/// Require at least one cased character and no non-uppercase cased characters.
#[expect(
    clippy::unnecessary_wraps,
    reason = "Native method callbacks share the fallible PyResult ABI."
)]
pub(super) fn isupper(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(uniform_case(
        receiver(this),
        unicode::isupper,
        false,
    )))
}
/// Validate titlecase transitions using the original code points.
#[expect(
    clippy::unnecessary_wraps,
    reason = "Native method callbacks share the fallible PyResult ABI."
)]
pub(super) fn istitle(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mut previous = false;
    let mut cased = false;
    for cp in code_points(receiver(this)) {
        if unicode::istitle(cp) {
            if previous {
                return Ok(Value::FALSE);
            }
            previous = true;
            cased = true;
        } else if unicode::islower(cp) {
            if !previous {
                return Ok(Value::FALSE);
            }
            previous = true;
            cased = true;
        } else {
            previous = false;
        }
    }
    Ok(Value::from_bool(cased))
}

/// Validate Python's underscore-or-XID-start and XID-continue identifier grammar.
#[expect(
    clippy::unnecessary_wraps,
    reason = "Native method callbacks share the fallible PyResult ABI."
)]
pub(super) fn isidentifier(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mut points = code_points(receiver(this));
    Ok(Value::from_bool(
        points
            .next()
            .is_some_and(|cp| cp == 95 || unicode::is_xid_start(cp))
            && points.all(unicode::is_xid_continue),
    ))
}

#[cfg(test)]
mod tests {
    use super::{latin1_lower, latin1_upper};

    #[test]
    fn latin1_tables_match_unicode_mappings() {
        for unit in 0..=255_u8 {
            let cp = u32::from(unit);
            let lower = [u32::from(latin1_lower(unit))];
            assert_eq!(unicode::lower(cp).as_slice(), lower, "{cp:#x}");
            if !matches!(unit, 0xB5 | 0xDF | 0xFF) {
                let upper = [u32::from(latin1_upper(unit))];
                assert_eq!(unicode::upper(cp).as_slice(), upper, "{cp:#x}");
                assert_eq!(unicode::casefold(cp).as_slice(), lower, "{cp:#x}");
            }
        }
    }
}
