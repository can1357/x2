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

/// Whether U+03A3 at `position` of `text` is at the end of a word (Unicode `Final_Sigma`),
/// so its lowercase is U+03C2; shared by Python's and JavaScript's lowercase conversions.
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

/// The first unit of the nonempty ASCII `units` that `conversion` changes, if any.
fn ascii_change(units: &[u8], conversion: Conversion) -> Option<usize> {
    match conversion {
        Conversion::Lower | Conversion::Fold => units.iter().position(u8::is_ascii_uppercase),
        Conversion::Upper => units.iter().position(u8::is_ascii_lowercase),
        Conversion::Swap => units.iter().position(u8::is_ascii_alphabetic),
        Conversion::Capitalize => {
            if units[0].is_ascii_lowercase() {
                Some(0)
            } else {
                units[1..]
                    .iter()
                    .position(u8::is_ascii_uppercase)
                    .map(|index| index + 1)
            }
        }
        Conversion::Title => {
            let mut previous_cased = false;
            units.iter().position(|&unit| {
                let changes = if previous_cased {
                    unit.is_ascii_uppercase()
                } else {
                    unit.is_ascii_lowercase()
                };
                previous_cased = unit.is_ascii_alphabetic();
                changes
            })
        }
    }
}

/// [`convert`] of an ASCII string whose unit `first` is the first one `conversion` changes:
/// the unchanged prefix copied, the rest mapped unit by unit, into one exact-size allocation.
fn convert_ascii(
    rt: &mut Rt,
    units: &[u8],
    conversion: Conversion,
    first: usize,
) -> PyResult<Value> {
    super::narrow_with(rt, units.len(), 127, |output| {
        let (kept, output) = output.split_at_mut(first);
        map_units(kept, &units[..first], |unit| unit);
        let rest = &units[first..];
        match conversion {
            Conversion::Lower | Conversion::Fold => {
                map_units(output, rest, |unit| unit.to_ascii_lowercase());
            }
            Conversion::Upper => map_units(output, rest, |unit| unit.to_ascii_uppercase()),
            Conversion::Swap => map_units(output, rest, |unit| {
                if unit.is_ascii_alphabetic() {
                    unit ^ 0x20
                } else {
                    unit
                }
            }),
            Conversion::Capitalize => {
                map_units(output, rest, |unit| unit.to_ascii_lowercase());
                if first == 0 {
                    output[0].write(rest[0].to_ascii_uppercase());
                }
            }
            Conversion::Title => {
                let mut previous_cased = first != 0 && units[first - 1].is_ascii_alphabetic();
                for (slot, &unit) in output.iter_mut().zip(rest) {
                    slot.write(if previous_cased {
                        unit.to_ascii_lowercase()
                    } else {
                        unit.to_ascii_uppercase()
                    });
                    previous_cased = unit.is_ascii_alphabetic();
                }
            }
        }
    })
}

/// [`convert`] of a non-ASCII Latin-1 string whose result maps each unit to one Latin-1
/// unit (lower; upper and casefold without U+00B5, U+00DF or U+00FF), so it stays non-ASCII;
/// `None` for the other conversions.
fn convert_latin1(
    rt: &mut Rt,
    text: Gc<Str>,
    units: &[u8],
    conversion: Conversion,
) -> Option<PyResult<Value>> {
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
    Some(if lower {
        convert_latin1_by(rt, text, units, latin1_lower)
    } else {
        convert_latin1_by(rt, text, units, latin1_upper)
    })
}

/// [`convert_latin1`] by `map`: `text` unchanged when `map` keeps every unit, else the
/// unchanged prefix copied and the rest mapped into one allocation.
#[inline(always)]
fn convert_latin1_by(
    rt: &mut Rt,
    text: Gc<Str>,
    units: &[u8],
    map: impl Fn(u8) -> u8,
) -> PyResult<Value> {
    let Some(first) = units.iter().position(|&unit| map(unit) != unit) else {
        return unchanged(rt, text);
    };
    super::narrow_with(rt, units.len(), 255, |output| {
        let (kept, rest) = output.split_at_mut(first);
        map_units(kept, &units[..first], |unit| unit);
        map_units(rest, &units[first..], map);
    })
}

/// The result of a conversion that maps every code point of `text` to itself: `text` when
/// it is an exact str, else an exact copy (the shared string for one Latin-1 character).
fn unchanged(rt: &mut Rt, text: Gc<Str>) -> PyResult<Value> {
    if len(text) == 1 && let Some(shared) = super::char_at(rt, text, 0) {
        return Ok(shared);
    }
    super::exact(rt, text)
}

/// `conversion` of the receiver. The code points are scanned up to the first one the
/// conversion changes; when there is none the result is the receiver itself (an exact copy
/// for a subclass), else the unchanged prefix is copied and the rest converted, once.
fn convert(rt: &mut Rt, this: Value, conversion: Conversion) -> PyResult<Value> {
    let text = receiver(this);
    if len(text) == 0 {
        return Ok(rt.shared.get_mut().consts.empty_str);
    }
    let flag = match conversion {
        Conversion::Lower => super::LOWER_UNCHANGED,
        Conversion::Upper => super::UPPER_UNCHANGED,
        _ => 0,
    };
    if text.state.get() & flag != 0 { return unchanged(rt, text); }
    if let Some(units) = text.narrow() {
        if super::is_ascii(text) {
            let Some(first) = ascii_change(units, conversion) else {
                text.state.set(text.state.get() | flag);
                return unchanged(rt, text);
            };
            let result = convert_ascii(rt, units, conversion, first)?;
            if flag != 0 {
                let result = Gc::<Str>::exact(result).expect("exact case conversion");
                result.state.set(result.state.get() | flag);
            }
            return Ok(result);
        }
        if let Some(result) = convert_latin1(rt, text, units, conversion) {
            return result;
        }
    }
    // Empty until the first changed code point, which copies the unchanged prefix.
    let mut result = Builder::new();
    let mut started = false;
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
        let sigma = matches!(action, Conversion::Lower) && cp == 0x3A3 && final_sigma(text, index);
        let mapping = match action {
            _ if sigma => None,
            Conversion::Lower => Some(unicode::lower(cp)),
            Conversion::Upper => Some(unicode::upper(cp)),
            Conversion::Title => Some(unicode::title(cp)),
            Conversion::Fold => Some(unicode::casefold(cp)),
            Conversion::Swap | Conversion::Capitalize => None,
        };
        if !started && (sigma || mapping.is_some_and(|mapping| mapping.as_slice() != [cp])) {
            result.reserve(rt, len(text))?;
            result.extend(rt, code_points(text).take(index))?;
            started = true;
        }
        if started {
            match mapping {
                _ if sigma => result.push(rt, 0x3C2)?,
                Some(mapping) => result.extend(rt, mapping.as_slice().iter().copied())?,
                None => result.push(rt, cp)?,
            }
        }
        if matches!(conversion, Conversion::Title) {
            previous_cased = unicode::is_cased(cp);
        }
    }
    if started {
        result.finish(rt)
    } else {
        text.state.set(text.state.get() | flag);
        unchanged(rt, text)
    }
}

/// Locale-independent Unicode case conversion for a JS string receiver. The Python
/// operations below use the same mappings, including context-sensitive final sigma.
pub fn change_case(rt: &mut Rt, text: Gc<Str>, upper: bool) -> PyResult<Value> {
    convert(rt, text.value(rt), if upper { Conversion::Upper } else { Conversion::Lower })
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
    let text = receiver(this);
    if super::is_ascii(text)
        && let Some(units) = text.narrow()
    {
        return Ok(Value::from_bool(
            units
                .split_first()
                .is_some_and(|(&first, rest)| {
                    (first == b'_' || first.is_ascii_alphabetic())
                        && rest.iter().all(|&b| b == b'_' || b.is_ascii_alphanumeric())
                }),
        ));
    }
    let mut points = code_points(text);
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
