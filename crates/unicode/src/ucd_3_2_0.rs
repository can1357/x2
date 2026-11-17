//! The Unicode 3.2.0 view behind `CPython`'s `unicodedata.ucd_3_2_0`.
//!
//! `CPython` derives this view from the current database plus per-character
//! change records, so some answers deliberately mix versions: `digit` and the
//! combining classes used by normalization are always current, and characters
//! unassigned in 3.2.0 keep their current digit value. Every answer here is
//! generated from `CPython` 3.15.2's own `ucd_3_2_0` object.

use crate::{
    Category, Name, bidirectional_of, category_of, decimal_of, decomposition_of, digit_of,
    east_asian_width_of, mirrored_of, names, numeric_of, record_3_2_0, tables,
};

/// The Unicode database version of this view.
pub const UNICODE_VERSION: &str = tables::VERSION_3_2_0;

/// Return `ucd_3_2_0.category(chr(cp))`.
pub fn category(cp: u32) -> Category {
    category_of(record_3_2_0(cp))
}

/// Return the 3.2.0 bidirectional class, or the empty string for undefined classes.
pub fn bidirectional(cp: u32) -> &'static str {
    bidirectional_of(record_3_2_0(cp))
}

/// Return the 3.2.0 East Asian width abbreviation.
pub fn east_asian_width(cp: u32) -> &'static str {
    east_asian_width_of(record_3_2_0(cp))
}

/// Return the 3.2.0 canonical combining class (zero for characters unassigned in 3.2.0).
pub fn combining(cp: u32) -> u8 {
    record_3_2_0(cp)[3]
}

/// Return whether the character has the mirrored property in 3.2.0.
pub fn mirrored(cp: u32) -> bool {
    mirrored_of(record_3_2_0(cp))
}

/// Return the 3.2.0 decomposition in `unicodedata.decomposition` string format.
pub fn decomposition(cp: u32) -> &'static str {
    decomposition_of(record_3_2_0(cp))
}

/// Return the optional 3.2.0 decimal value.
pub fn decimal(cp: u32) -> Option<u8> {
    decimal_of(record_3_2_0(cp))
}

/// Return the optional digit value, which `CPython` takes from the current database.
pub fn digit(cp: u32) -> Option<u8> {
    digit_of(record_3_2_0(cp))
}

/// Return the optional 3.2.0 numeric value as `CPython`'s double.
pub fn numeric(cp: u32) -> Option<f64> {
    let record = record_3_2_0(cp);
    if category_of(record) == Category::Unassigned {
        return None;
    }
    match tables::NUMERIC_3_2_0.binary_search_by_key(&cp, |&(point, _)| point) {
        Ok(index) => tables::NUMERIC_3_2_0[index].1,
        Err(_) => numeric_of(record).map(crate::Rational::to_f64),
    }
}

/// Return `ucd_3_2_0.name(chr(cp), None)`: the current name of characters assigned in 3.2.0.
pub fn name(cp: u32) -> Option<Name> {
    if category(cp) == Category::Unassigned {
        return None;
    }
    names::name(cp)
}

/// The single code point `CPython` substitutes before decomposing `cp` in 3.2.0 normalization.
pub(crate) fn normalization_correction(cp: u32) -> Option<u32> {
    tables::NORMALIZATION_3_2_0
        .binary_search_by_key(&cp, |&(point, _)| point)
        .ok()
        .map(|index| tables::NORMALIZATION_3_2_0[index].1)
}
