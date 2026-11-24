//! `Intl.Collator` (JSC's `IntlCollator`): `UCollator`s opened for the locale
//! `internal:intl/collator` resolves, configured with the attributes JSC sets, and JSC's
//! `compareStrings`, including its ASCII fast path over the UCA DUCET weights
//! (`compareASCIIWithUCADUCET` in `IntlObjectInlines.h`).
//!
//! `String.prototype.localeCompare` reaches the same comparison through [`locale_compare`],
//! with JSC's cached default collator for calls without locales or options.
//!
//! JSC's `checkICULocaleInvariants` is a debug-build assertion that every available locale
//! whose collator passes the fast-path attribute check agrees with the DUCET tables for
//! ASCII; it has no effect in the release build Bun ships, so nothing here reproduces it.

use abi::Value;
use objects::native::NativeObject;
use objects::string::{self, Str};
use objects::{Gc, MethodDef, PyResult, Rt};

use super::{alloc, arg, c_string, flag, int, natives, payload, strings};
use crate::js_runtime::{int_value, state_rt, utf16_units, vm_of};
use crate::registry::StateKey;

pub(super) static FUNCTIONS: &[MethodDef] = natives! {
    "collatorCollations" => collations(locale);
    "collatorOpen" => open(locale, sensitivity, case_first, numeric, ignore_punctuation, plain);
    "collatorIgnoresPunctuation" => ignores_punctuation(collator);
    "collatorCompare" => compare(collator, x, y);
};

/// The collator `String.prototype.localeCompare` uses without locales and options
/// (`JSGlobalObject::defaultCollator`).
static DEFAULT_COLLATOR: StateKey = StateKey::new("js.intl.default_collator");

/// Only the warmed default collator compares exact strings without a guest call.
pub(crate) fn default_collator_ready(rt: &Rt) -> bool {
    !state_rt(rt, &DEFAULT_COLLATOR).is_unbound()
}

/// An open `UCollator` with what JSC derives from it once opened.
pub(super) struct Collator {
    /// The ICU collator.
    collator: icu::Owned<icu::UCollator>,
    /// `UCOL_ALTERNATE_HANDLING` is `UCOL_SHIFTED` (`m_ignorePunctuation`).
    ignore_punctuation: bool,
    /// JSC's `canDoASCIIUCADUCETComparison`: the collator orders ASCII exactly as the root
    /// collation's DUCET does.
    ascii_ducet: bool,
}

// SAFETY: the payload holds no GC references; dropping it only closes the collator, which
// runs no guest code and allocates nothing on the GC heap.
unsafe impl NativeObject for Collator {}

// ---------------------------------------------------------------------------------------
// Natives.
// ---------------------------------------------------------------------------------------

/// `collatorCollations(locale)`: the `co` values of `[[SortLocaleData]][locale]` after the
/// leading `null`: `ucol_getKeywordValuesForLocale("collation", …)` without `standard` and
/// `search`, ICU names mapped to their BCP 47 types (`IntlCollator::sortLocaleData`). An
/// ICU failure leaves the list empty, as JSC's loop does.
fn collations(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let locale = c_string(rt, arg(args, 0))?;
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: NUL-terminated keyword and locale; ICU writes the status.
    let enumeration = unsafe { icu::ucol_getKeywordValuesForLocale(c"collation".as_ptr(), locale.as_ptr(), 0, &raw mut status) };
    // SAFETY: a fresh enumeration (or null) that `take_strings` closes.
    let values = unsafe { icu::take_strings(enumeration) };
    if icu::failure(status) {
        return strings::<&str>(rt, &[]);
    }
    let values = values.unwrap_or_default();
    let out: Vec<&str> = values
        .iter()
        .map(String::as_str)
        .filter(|&collation| collation != "standard" && collation != "search")
        .map(super::locale::collation_to_bcp47)
        .collect();
    strings(rt, &out)
}

/// `collatorOpen(locale, sensitivity, caseFirst, numeric, ignorePunctuation, plain)`: JSC's
/// `ucol_open` and attribute sequence from `initializeCollator`. `sensitivity` is 0 base,
/// 1 accent, 2 case, 3 variant; `caseFirst` 0 false, 1 lower, 2 upper; `ignorePunctuation`
/// is `true`, `false` or `undefined` (leave the locale's default); `plain` says the usage is
/// `sort` with the default collation (the half of JSC's fast-path condition ICU cannot
/// report). `undefined` when `ucol_open` fails.
fn open(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let locale = c_string(rt, arg(args, 0))?;
    let sensitivity = int(rt, arg(args, 1))?;
    let case_first = int(rt, arg(args, 2))?;
    let numeric = flag(arg(args, 3));
    let ignore_punctuation = arg(args, 4);
    let plain = flag(arg(args, 5));

    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: NUL-terminated locale; ICU writes the status.
    let pointer = unsafe { icu::ucol_open(locale.as_ptr(), &raw mut status) };
    // SAFETY: ICU hands over a fresh collator (or null); `Owned` closes it.
    let collator = unsafe { icu::Owned::new(pointer, icu::ucol_close) };
    if icu::failure(status) || collator.is_null() {
        return Ok(Value::UNDEFINED);
    }
    let handle = collator.get();

    let (strength, case_level) = match sensitivity {
        0 => (icu::UCOL_PRIMARY, icu::UCOL_OFF),
        1 => (icu::UCOL_SECONDARY, icu::UCOL_OFF),
        2 => (icu::UCOL_PRIMARY, icu::UCOL_ON),
        _ => (icu::UCOL_TERTIARY, icu::UCOL_OFF),
    };
    let case_first_value = match case_first {
        1 => icu::UCOL_LOWER_FIRST,
        2 => icu::UCOL_UPPER_FIRST,
        _ => icu::UCOL_OFF,
    };
    let mut attributes = vec![
        (icu::UCOL_STRENGTH, strength),
        (icu::UCOL_CASE_LEVEL, case_level),
        (icu::UCOL_CASE_FIRST, case_first_value),
        (icu::UCOL_NUMERIC_COLLATION, if numeric { icu::UCOL_ON } else { icu::UCOL_OFF }),
    ];
    if ignore_punctuation == Value::TRUE {
        attributes.push((icu::UCOL_ALTERNATE_HANDLING, icu::UCOL_SHIFTED));
    } else if ignore_punctuation == Value::FALSE {
        attributes.push((icu::UCOL_ALTERNATE_HANDLING, icu::UCOL_NON_IGNORABLE));
    }
    attributes.push((icu::UCOL_NORMALIZATION_MODE, icu::UCOL_ON));
    // One status threads through the sequence, as in JSC: after a failure ICU skips the rest.
    for (attribute, value) in attributes {
        // SAFETY: a live collator; ICU writes the status.
        unsafe { icu::ucol_setAttribute(handle, attribute, value, &raw mut status) };
    }
    // SAFETY: a live collator; ICU writes the status.
    let alternate = unsafe { icu::ucol_getAttribute(handle, icu::UCOL_ALTERNATE_HANDLING, &raw mut status) };
    let ignore_punctuation = alternate == icu::UCOL_SHIFTED;

    let eligible = plain && sensitivity == 3 && case_first == 0 && !numeric && !ignore_punctuation;
    // SAFETY: a live collator.
    let ascii_ducet = eligible && unsafe { has_root_ascii_order(handle) };
    alloc(rt, Collator { collator, ignore_punctuation, ascii_ducet })
}

/// JSC's `canDoASCIIUCADUCETComparisonWithUCollator`: every attribute that affects ASCII
/// ordering has its root default, and the collator has no tailoring rules.
///
/// # Safety
/// `collator` is a live collator.
unsafe fn has_root_ascii_order(collator: *mut icu::UCollator) -> bool {
    const DEFAULTS: [(icu::UColAttribute, icu::UColAttributeValue); 6] = [
        (icu::UCOL_FRENCH_COLLATION, icu::UCOL_OFF),
        (icu::UCOL_ALTERNATE_HANDLING, icu::UCOL_NON_IGNORABLE),
        (icu::UCOL_STRENGTH, icu::UCOL_TERTIARY),
        (icu::UCOL_CASE_LEVEL, icu::UCOL_OFF),
        (icu::UCOL_CASE_FIRST, icu::UCOL_OFF),
        (icu::UCOL_NUMERIC_COLLATION, icu::UCOL_OFF),
    ];
    for (attribute, expected) in DEFAULTS {
        let mut status = icu::U_ZERO_ERROR;
        // SAFETY: the caller's live collator; ICU writes the status.
        let value = unsafe { icu::ucol_getAttribute(collator, attribute, &raw mut status) };
        if value != expected {
            return false;
        }
    }
    let mut length = 0;
    // SAFETY: the caller's live collator; ICU writes the length.
    unsafe { icu::ucol_getRules(collator, &raw mut length) };
    length == 0
}

/// `collatorIgnoresPunctuation(collator)`: the resolved `ignorePunctuation`.
fn ignores_punctuation(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let collator = payload::<Collator>(rt, &value)?;
    Ok(Value::from_bool(collator.ignore_punctuation))
}

/// `collatorCompare(collator, x, y)`: JSC's `compareStrings` on two strings: -1, 0 or 1.
fn compare(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let collator = payload::<Collator>(rt, &value)?;
    let x = string_arg(rt, arg(args, 1))?;
    let y = string_arg(rt, arg(args, 2))?;
    Ok(int_value(i64::from(compare_strings(collator, x, y))))
}

/// A string argument.
fn string_arg(rt: &mut Rt, value: Value) -> PyResult<Gc<Str>> {
    Gc::<Str>::exact(value).ok_or_else(|| crate::js_runtime::type_error(rt, "internal:icu: expected a string"))
}

// ---------------------------------------------------------------------------------------
// `String.prototype.localeCompare`.
// ---------------------------------------------------------------------------------------

/// `String.prototype.localeCompare` after its `ToString` steps (`stringProtoFuncLocaleCompare`):
/// compares `text` with `that` using the cached default collator when `locales` and
/// `options` are both `undefined`, else the collator `internal:intl/collator` creates for
/// them (which caches the last string `locales` as JSC's `cachedLocaleCompareCollator`).
///
/// # Errors
/// Whatever constructing the collator throws.
pub(crate) fn locale_compare(rt: &mut Rt, text: Value, that: Value, locales: Value, options: Value) -> PyResult<Value> {
    let default = locales.is_undefined() && options.is_undefined();
    if default {
        let cached = state_rt(rt, &DEFAULT_COLLATOR);
        if !cached.is_unbound() {
            // No allocation or guest call on this path. The arguments and the collator
            // need no scratch roots; the VM state itself owns the collator.
            let collator = payload::<Collator>(rt, &cached)?;
            let x = string_arg(rt, text)?;
            let y = string_arg(rt, that)?;
            return Ok(int_value(i64::from(compare_strings(collator, x, y))));
        }
    }
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, text);
        roots.set(1, that);
        let collator = super::call_export(rt, "internal:intl/collator", "localeCompareCollator", &[locales, options])?;
        if default {
            vm_of(rt).set_state(&DEFAULT_COLLATOR, collator);
        }
        roots.set(2, collator);
        let (text, that, collator) = (roots[0], roots[1], roots[2]);
        let collator = payload::<Collator>(rt, &collator)?;
        let x = string_arg(rt, text)?;
        let y = string_arg(rt, that)?;
        Ok(int_value(i64::from(compare_strings(collator, x, y))))
    })
}

// ---------------------------------------------------------------------------------------
// Comparison.
// ---------------------------------------------------------------------------------------

/// The code units of a string: its Latin-1 storage when narrow, else UTF-16.
enum Units<'a> {
    /// A width-1 string's units.
    Narrow(&'a [u8]),
    /// Any other string as UTF-16.
    Wide(std::borrow::Cow<'a, [u16]>),
}

impl<'a> Units<'a> {
    /// The units of `text`.
    fn of(text: &'a Gc<Str>) -> Self {
        match string::narrow_units(text) {
            Some(units) => Self::Narrow(units),
            None => Self::Wide(match string::ucs2_units(text) {
                Some(units) => std::borrow::Cow::Borrowed(units),
                None => std::borrow::Cow::Owned(utf16_units(*text)),
            }),
        }
    }

    /// The units as UTF-16 (for `ucol_strcoll`).
    fn utf16<'s>(&'s self, short: &'s mut [u16; 64]) -> std::borrow::Cow<'s, [u16]> {
        match self {
            Self::Narrow(units) if units.len() <= short.len() => {
                let widened = &mut short[..units.len()];
                for (dst, src) in widened.iter_mut().zip(*units) {
                    *dst = u16::from(*src);
                }
                std::borrow::Cow::Borrowed(widened)
            }
            Self::Narrow(units) => std::borrow::Cow::Owned(units.iter().map(|&unit| u16::from(unit)).collect()),
            Self::Wide(units) => std::borrow::Cow::Borrowed(units),
        }
    }
}

/// `IntlCollator::compareStrings`: the ASCII DUCET fast path when the collator allows it
/// and it decides, else `ucol_strcoll`. (JSC's `ucol_strcollUTF8` for ASCII-only Latin-1
/// strings orders exactly as `ucol_strcoll` does on the same text.)
pub(super) fn compare_strings(collator: &Collator, x: Gc<Str>, y: Gc<Str>) -> i32 {
    if x.as_ptr() == y.as_ptr() {
        return icu::UCOL_EQUAL;
    }
    if collator.ascii_ducet
        && let (Some(a), Some(b)) = (string::narrow_units(&x), string::narrow_units(&y))
        && let Some(order) = compare_ascii_with_ducet(a, b)
    {
        return order;
    }
    compare_other(collator, x, y)
}

/// Non-ASCII, wider strings or tailored collators. Keep their conversion buffers out
/// of the common entry's stack frame.
#[inline(never)]
fn compare_other(collator: &Collator, x: Gc<Str>, y: Gc<Str>) -> i32 {
    let x_units = Units::of(&x);
    let y_units = Units::of(&y);
    if collator.ascii_ducet {
        let fast = match (&x_units, &y_units) {
            (Units::Narrow(_), Units::Narrow(_)) => None, // already tried above
            (Units::Narrow(a), Units::Wide(b)) => compare_ascii_with_ducet(a, b),
            (Units::Wide(a), Units::Narrow(b)) => compare_ascii_with_ducet(a, b),
            (Units::Wide(a), Units::Wide(b)) => compare_ascii_with_ducet(a, b),
        };
        if let Some(order) = fast {
            return order;
        }
    }
    let (mut short_a, mut short_b) = ([0; 64], [0; 64]);
    let a = x_units.utf16(&mut short_a);
    let b = y_units.utf16(&mut short_b);
    // SAFETY: a live collator; both buffers outlive the call and hold the given lengths.
    unsafe { icu::ucol_strcoll(collator.collator.get(), a.as_ptr(), utf16_length(&a), b.as_ptr(), utf16_length(&b)) }
}

/// A buffer length as ICU's `int32_t` (JS strings stay below `i32::MAX` units).
fn utf16_length(units: &[u16]) -> i32 {
    i32::try_from(units.len()).unwrap_or(i32::MAX)
}

/// The UCA DUCET level-1 (primary) weights of ASCII, `ducetLevel1Weights` in JSC's
/// `IntlObject.cpp`: a total order of the printable characters and the whitespace controls;
/// 0 marks characters the fast path does not handle.
const DUCET_LEVEL1_WEIGHTS: [u8; 128] = [
    0, 0, 0, 0, 0, 0, 0, 0, //
    0, 1, 2, 3, 4, 5, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, //
    6, 12, 16, 28, 38, 29, 27, 15, //
    17, 18, 24, 32, 9, 8, 14, 25, //
    39, 40, 41, 42, 43, 44, 45, 46, //
    47, 48, 11, 10, 33, 34, 35, 13, //
    23, 49, 50, 51, 52, 53, 54, 55, //
    56, 57, 58, 59, 60, 61, 62, 63, //
    64, 65, 66, 67, 68, 69, 70, 71, //
    72, 73, 74, 19, 26, 20, 31, 7, //
    30, 49, 50, 51, 52, 53, 54, 55, //
    56, 57, 58, 59, 60, 61, 62, 63, //
    64, 65, 66, 67, 68, 69, 70, 71, //
    72, 73, 74, 21, 36, 22, 37, 0, //
];

/// The UCA DUCET level-3 (tertiary) weights of ASCII, `ducetLevel3Weights`: 1 for the Latin
/// capitals, 0 otherwise (level 2 is all zeros).
const fn ducet_level3_weight(unit: u32) -> u8 {
    if unit >= b'A' as u32 && unit <= b'Z' as u32 { 1 } else { 0 }
}

/// A code unit of either string width.
trait Unit: Copy {
    /// The unit's value.
    fn get(self) -> u32;
}

impl Unit for u8 {
    fn get(self) -> u32 {
        u32::from(self)
    }
}

impl Unit for u16 {
    fn get(self) -> u32 {
        u32::from(self)
    }
}

/// The DUCET primary weight of `unit`, or 0 when the fast path cannot handle it
/// (`canUseASCIIUCADUCETComparison`).
fn level1_weight(unit: u32) -> u8 {
    if unit < 128 { DUCET_LEVEL1_WEIGHTS[unit as usize] } else { 0 }
}

/// Latin-1 letters canonically equivalent to an ASCII letter plus a secondary accent.
///
/// Their root primary weight is the base letter's. Only use *distinct* primaries to
/// decide: equal primaries still need the secondary level, expansions and context in ICU.
const fn latin1_primary(unit: u32) -> u8 {
    let base = match unit {
        0..=127 => return DUCET_LEVEL1_WEIGHTS[unit as usize],
        0xc0..=0xc5 | 0xe0..=0xe5 => b'a',
        0xc7 | 0xe7 => b'c',
        0xc8..=0xcb | 0xe8..=0xeb => b'e',
        0xcc..=0xcf | 0xec..=0xef => b'i',
        0xd1 | 0xf1 => b'n',
        0xd2..=0xd6 | 0xf2..=0xf6 => b'o',
        0xd9..=0xdc | 0xf9..=0xfc => b'u',
        0xdd | 0xfd | 0xff => b'y',
        _ => return 0,
    };
    DUCET_LEVEL1_WEIGHTS[base as usize]
}

/// `followedByNonLatinCharacter`: the unit after `index` exists and is outside Latin-1, so
/// it might combine with the unit at `index` (always false for Latin-1 strings).
fn followed_by_non_latin<T: Unit>(units: &[T], index: usize) -> bool {
    units.get(index + 1).is_some_and(|unit| unit.get() > 0xFF)
}

/// `compareASCIIWithUCADUCET`: the order of two strings when their ASCII prefix decides it
/// under the UCA DUCET, else `None`.
fn compare_ascii_with_ducet<A: Unit, B: Unit>(x: &[A], y: &[B]) -> Option<i32> {
    let mut tertiary = icu::UCOL_EQUAL;
    let common = x.len().min(y.len());
    for position in 0..common {
        let left = level1_weight(x[position].get());
        let right = level1_weight(y[position].get());
        if left == 0 || right == 0 {
            // A following unit of a wider string could combine with this one. Narrow
            // strings have no combining accents, so a distinct Latin-1 primary decides.
            if size_of::<A>() == 1 && size_of::<B>() == 1 {
                let left = latin1_primary(x[position].get());
                let right = latin1_primary(y[position].get());
                if left != 0 && right != 0 && left != right {
                    return Some(if left > right { icu::UCOL_GREATER } else { icu::UCOL_LESS });
                }
            }
            return None;
        }
        if left == right {
            if tertiary == icu::UCOL_EQUAL && x[position].get() != y[position].get() {
                tertiary = if ducet_level3_weight(x[position].get()) > ducet_level3_weight(y[position].get()) {
                    icu::UCOL_GREATER
                } else {
                    icu::UCOL_LESS
                };
            }
            continue;
        }
        if followed_by_non_latin(x, position) || followed_by_non_latin(y, position) {
            return None;
        }
        return Some(if left > right { icu::UCOL_GREATER } else { icu::UCOL_LESS });
    }
    if x.len() == y.len() {
        // Equal primaries. Their first tertiary difference was saved as we read them.
        return Some(tertiary);
    }
    if x.len() > y.len() {
        return (level1_weight(x[y.len()].get()) != 0).then_some(icu::UCOL_GREATER);
    }
    (level1_weight(y[x.len()].get()) != 0).then_some(icu::UCOL_LESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_fast_path_agrees_with_root_icu() {
        let mut status = icu::U_ZERO_ERROR;
        // SAFETY: root is a valid NUL-terminated locale; this test owns the handle.
        let raw = unsafe { icu::ucol_open(c"root".as_ptr(), &raw mut status) };
        assert!(!icu::failure(status) && !raw.is_null());
        // SAFETY: a fresh ICU handle, closed on drop.
        let collator = unsafe { icu::Owned::new(raw, icu::ucol_close) };
        let mut ascii = vec![Vec::new()];
        let mut state = 1_u32;
        while ascii.len() < 2000 {
            let len = ascii.len() % 13 + 1;
            let word: Vec<_> = (0..len).map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                b' ' + ((state >> 8) % 95) as u8
            }).collect();
            // Include prefix and equal-primary pairs, not just first-character decisions.
            ascii.push(word.to_ascii_lowercase());
            if ascii.len() < 2000 { ascii.push(word.to_ascii_uppercase()); }
            if ascii.len() < 2000 { ascii.push(word[..len - 1].to_vec()); }
        }
        let latin: Vec<_> = (0..=255).flat_map(|unit| [vec![unit], vec![b'a', unit, b'B']]).collect();
        for (sample, printable) in [(ascii, true), (latin, false)] {
            let wide: Vec<Vec<u16>> = sample.iter().map(|s| s.iter().copied().map(u16::from).collect()).collect();
            for (i, x) in sample.iter().enumerate() {
                for (j, y) in sample.iter().enumerate() {
                    let fast = compare_ascii_with_ducet(x.as_slice(), y.as_slice());
                    if !printable && fast.is_none() { continue; }
                    // SAFETY: the live handle and both UTF-16 buffers cover the given lengths.
                    let expected = unsafe {
                        icu::ucol_strcoll(collator.get(), wide[i].as_ptr(), wide[i].len() as i32,
                            wide[j].as_ptr(), wide[j].len() as i32)
                    };
                    assert_eq!(fast, Some(expected), "{x:?} vs {y:?}");
                }
            }
        }
    }
}
