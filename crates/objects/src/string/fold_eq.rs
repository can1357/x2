//! Equalities the tracing JIT fuses so that the temporaries are never built:
//! `x.lower() == y.lower()` and its one-sided forms ([`case_eq`], WTF's
//! `equalIgnoringASCIICase`, Go's `EqualFold`), and `text[start:end] == other`
//! ([`slice_eq`]). Each answers exactly what comparing the real results answers.

use abi::Value;

use crate::layout::equal_bytes;
use crate::runtime::try_rooted;
use crate::{Gc, PyResult, Rt};

use super::{Str, case, eq, len};

/// The case conversion a fused equality applies.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CaseMap {
    /// `str.lower` / `String.prototype.toLowerCase`.
    Lower,
    /// `str.upper` / `String.prototype.toUpperCase`.
    Upper,
    /// `str.casefold`.
    Fold,
}

/// The full lowercase mapping of a Latin-1 unit, always one Latin-1 code point.
const fn lower_unit(unit: u8) -> u32 {
    match unit {
        b'A'..=b'Z' | 0xC0..=0xD6 | 0xD8..=0xDE => unit as u32 + 0x20,
        _ => unit as u32,
    }
}

/// The conversion of the Latin-1 unit `unit` when it is one code point (U+00B5 and U+00FF
/// leave Latin-1 under `upper`, U+00B5 under `casefold`); `None` for U+00DF, which expands
/// to two under both.
const fn convert_unit(unit: u8, map: CaseMap) -> Option<u32> {
    match (map, unit) {
        (CaseMap::Lower, _) => Some(lower_unit(unit)),
        (CaseMap::Upper | CaseMap::Fold, 0xDF) => None,
        (CaseMap::Upper, 0xB5) => Some(0x39C),
        (CaseMap::Upper, 0xFF) => Some(0x178),
        (CaseMap::Upper, b'a'..=b'z' | 0xE0..=0xF6 | 0xF8..=0xFE) => Some(unit as u32 - 0x20),
        (CaseMap::Upper, _) => Some(unit as u32),
        (CaseMap::Fold, 0xB5) => Some(0x3BC),
        (CaseMap::Fold, _) => Some(lower_unit(unit)),
    }
}

/// `map(a) == map(b)` (`both`), else `map(a) == b`, for two Latin-1 strs, unit by unit and
/// without allocating.
///
/// Python's and JavaScript's conversions agree on Latin-1. `None` when either str is wider
/// (unless its conversion is known unchanged) or an expanding unit decides the answer.
pub fn latin1_case_eq(a: Gc<Str>, b: Gc<Str>, map: CaseMap, both: bool) -> Option<bool> {
    // The normal case conversions cache this proof on immutable strings. Catalog
    // names (and other already-normalized keys) need only an ordinary equality.
    let unchanged = match map {
        CaseMap::Lower => super::LOWER_UNCHANGED,
        CaseMap::Upper => super::UPPER_UNCHANGED,
        CaseMap::Fold => 0,
    };
    if a.state.get() & unchanged != 0 && (!both || b.state.get() & unchanged != 0) {
        return Some(eq(a, b));
    }
    let (left, right) = (a.narrow()?, b.narrow()?);
    let right_unit = |unit: u8| if both { convert_unit(unit, map) } else { Some(u32::from(unit)) };
    if left.len() != right.len() {
        // Lowercase never expands a Latin-1 unit; only sharp S can expand in the
        // other maps. A one-to-one conversion leaves the lengths apart.
        return (map == CaseMap::Lower || !left.contains(&0xdf) && (!both || !right.contains(&0xdf))).then_some(false);
    }
    for (&x, &y) in left.iter().zip(right) {
        // Every earlier unit converted to one code point: a difference here is a
        // difference of the converted strs at this index.
        if convert_unit(x, map)? != right_unit(y)? {
            return Some(false);
        }
    }
    Some(true)
}

/// [`latin1_case_eq`] for any strs, with Python's conversions (`str.lower`, `str.upper`,
/// `str.casefold`, final sigma and special casing included) when the shortcut declines:
/// those build the converted strs.
///
/// # Errors
/// `MemoryError` from a conversion.
pub fn case_eq(rt: &mut Rt, a: Gc<Str>, b: Gc<Str>, map: CaseMap, both: bool) -> PyResult<bool> {
    if let Some(equal) = latin1_case_eq(a, b, map, both) {
        return Ok(equal);
    }
    let convert: fn(&mut Rt, Value) -> PyResult<Value> = match map {
        CaseMap::Lower => case::lower,
        CaseMap::Upper => case::upper,
        CaseMap::Fold => case::casefold,
    };
    let this = a.value(rt);
    let converted = convert(rt, this)?;
    let other = if both {
        try_rooted(rt, 1, |rt, roots| {
            roots.set(0, converted);
            let this = b.value(rt);
            convert(rt, this)
        })?
    } else {
        b.value(rt)
    };
    let (Some(x), Some(y)) = (Gc::<Str>::downcast(converted), Gc::<Str>::downcast(other)) else {
        unreachable!("case conversions return strs");
    };
    Ok(eq(x, y))
}

/// `text[start:end] == other` for code-point bounds `start <= end <= len(text)`, without
/// building the slice. Storage is canonical: an `other` wider than `text` holds a code point
/// no slice of `text` holds.
pub fn slice_eq(text: Gc<Str>, start: usize, end: usize, other: Gc<Str>) -> bool {
    debug_assert!(start <= end && end <= len(text), "slice bounds out of range");
    let count = end - start;
    if count != len(other) {
        return false;
    }
    let width = text.width();
    if other.width() == width {
        // SAFETY: `start + count <= len(text)` and `count == len(other)`: both ranges lie
        // within the initialised payloads.
        return unsafe {
            equal_bytes(text.payload().add(start * width), other.payload(), count * width)
        };
    }
    other.width() < width && (0..count).all(|index| text.point(start + index) == other.point(index))
}

#[cfg(test)]
mod tests {
    use super::{CaseMap, convert_unit};

    /// Every Latin-1 unit's one-code-point conversion is its full Unicode mapping, and the
    /// shortcut declines exactly where that mapping has more than one code point.
    #[test]
    fn unit_conversions_match_unicode_mappings() {
        for unit in 0..=255_u8 {
            let cp = u32::from(unit);
            for (map, full) in [
                (CaseMap::Lower, unicode::lower(cp)),
                (CaseMap::Upper, unicode::upper(cp)),
                (CaseMap::Fold, unicode::casefold(cp)),
            ] {
                match convert_unit(unit, map) {
                    Some(point) => assert_eq!(full.as_slice(), [point], "{map:?} {cp:#x}"),
                    None => assert!(full.as_slice().len() > 1, "{map:?} {cp:#x}"),
                }
            }
        }
    }
}
