use abi::Value;
use unicode_normalization::UnicodeNormalization;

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

fn convert(rt: &mut Rt, this: Value, conversion: Conversion) -> PyResult<Value> {
    let text = receiver(this);
    if len(text) == 0 {
        return Ok(rt.consts.empty_str);
    }
    if super::is_ascii(text) {
        let output = if len(text) > 1 {
            Some(super::allocation(
                rt,
                rt.ty(crate::BuiltinType::Str),
                len(text),
                127,
            )?)
        } else {
            None
        };
        let mut previous_cased = false;
        for (index, cp) in code_points(text).enumerate() {
            let byte = cp as u8;
            let converted = match conversion {
                Conversion::Lower | Conversion::Fold => byte.to_ascii_lowercase(),
                Conversion::Upper => byte.to_ascii_uppercase(),
                Conversion::Title => {
                    if previous_cased {
                        byte.to_ascii_lowercase()
                    } else {
                        byte.to_ascii_uppercase()
                    }
                }
                Conversion::Capitalize => {
                    if index == 0 {
                        byte.to_ascii_uppercase()
                    } else {
                        byte.to_ascii_lowercase()
                    }
                }
                Conversion::Swap => {
                    if byte.is_ascii_lowercase() {
                        byte.to_ascii_uppercase()
                    } else {
                        byte.to_ascii_lowercase()
                    }
                }
            };
            if matches!(conversion, Conversion::Title) {
                previous_cased = byte.is_ascii_alphabetic();
            }
            if let Some(output) = output {
                super::write_point(output, index, u32::from(converted));
            } else {
                return Ok(rt.consts.latin1_chars[usize::from(converted)]);
            }
        }
        return Ok(output.expect("multi-character ASCII output").value(rt));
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
    ($name:ident, $predicate:path) => {
        #[doc = concat!("Apply the nonempty string ", stringify!($name), " predicate.")]
        pub(super) fn $name(_rt: &mut Rt, this: Value) -> PyResult<Value> {
            let text = receiver(this);
            Ok(Value::from_bool(
                len(text) != 0 && code_points(text).all($predicate),
            ))
        }
    };
}
predicate!(isalpha, unicode::isalpha);
predicate!(isalnum, unicode::isalnum);
predicate!(isdecimal, unicode::isdecimal);
predicate!(isdigit, unicode::isdigit);
predicate!(isnumeric, unicode::isnumeric);
predicate!(isspace, unicode::isspace);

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
    Ok(Value::from_bool(
        code_points(receiver(this)).all(unicode::isprintable),
    ))
}

fn uniform_case(text: Gc<Str>, predicate: fn(u32) -> bool) -> bool {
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

// UAX #31's stable category definitions plus the Other_ID exceptions. U+2E2F
// is Pattern_Syntax despite its letter category. NFKC closure produces XID;
// the category data comes exclusively from the CPython-versioned unicode crate.
fn id_start(cp: u32) -> bool {
    if cp == 0x2E2F {
        return false;
    }
    matches!(
        unicode::category(cp),
        unicode::Category::UppercaseLetter
            | unicode::Category::LowercaseLetter
            | unicode::Category::TitlecaseLetter
            | unicode::Category::ModifierLetter
            | unicode::Category::OtherLetter
            | unicode::Category::LetterNumber
    ) || matches!(cp, 0x1885 | 0x1886 | 0x2118 | 0x212E | 0x309B | 0x309C)
}
fn id_continue(cp: u32) -> bool {
    id_start(cp)
        || matches!(
            unicode::category(cp),
            unicode::Category::NonspacingMark
                | unicode::Category::SpacingMark
                | unicode::Category::DecimalNumber
                | unicode::Category::ConnectorPunctuation
        )
        || matches!(
            cp,
            0xB7 | 0x387 | 0x1369..=0x1371 | 0x19DA | 0x200C | 0x200D | 0x30FB | 0xFF65
        )
}
fn xid_start(cp: u32) -> bool {
    if cp == 95 {
        return true;
    }
    if !id_start(cp) {
        return false;
    }
    let Some(character) = char::from_u32(cp) else {
        return false;
    };
    let mut normalized = std::iter::once(character).nfkc();
    normalized.next().is_some_and(|c| id_start(u32::from(c)))
        && normalized.all(|c| id_continue(u32::from(c)))
}
fn xid_continue(cp: u32) -> bool {
    if !id_continue(cp) {
        return false;
    }
    let Some(character) = char::from_u32(cp) else {
        return false;
    };
    std::iter::once(character)
        .nfkc()
        .all(|c| id_continue(u32::from(c)))
}
/// Validate Python's underscore-or-XID-start and XID-continue identifier grammar.
#[expect(
    clippy::unnecessary_wraps,
    reason = "Native method callbacks share the fallible PyResult ABI."
)]
pub(super) fn isidentifier(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mut points = code_points(receiver(this));
    Ok(Value::from_bool(
        points.next().is_some_and(xid_start) && points.all(xid_continue),
    ))
}
