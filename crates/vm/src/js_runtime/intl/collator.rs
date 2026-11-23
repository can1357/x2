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
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, text);
        roots.set(1, that);
        let collator = if locales.is_undefined() && options.is_undefined() {
            let cached = state_rt(rt, &DEFAULT_COLLATOR);
            if cached.is_unbound() {
                let created = super::call_export(rt, "internal:intl/collator", "localeCompareCollator", &[Value::UNDEFINED, Value::UNDEFINED])?;
                vm_of(rt).set_state(&DEFAULT_COLLATOR, created);
                created
            } else {
                cached
            }
        } else {
            super::call_export(rt, "internal:intl/collator", "localeCompareCollator", &[locales, options])?
        };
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
    Wide(Vec<u16>),
}

impl<'a> Units<'a> {
    /// The units of `text`.
    fn of(text: &'a Gc<Str>) -> Self {
        match string::narrow_units(text) {
            Some(units) => Self::Narrow(units),
            None => Self::Wide(utf16_units(*text)),
        }
    }

    /// The units as UTF-16 (for `ucol_strcoll`).
    fn utf16(&self) -> std::borrow::Cow<'_, [u16]> {
        match self {
            Self::Narrow(units) => std::borrow::Cow::Owned(units.iter().map(|&unit| u16::from(unit)).collect()),
            Self::Wide(units) => std::borrow::Cow::Borrowed(units),
        }
    }
}

/// `IntlCollator::compareStrings`: the ASCII DUCET fast path when the collator allows it
/// and it decides, else `ucol_strcoll`. (JSC's `ucol_strcollUTF8` for ASCII-only Latin-1
/// strings orders exactly as `ucol_strcoll` does on the same text.)
pub(super) fn compare_strings(collator: &Collator, x: Gc<Str>, y: Gc<Str>) -> i32 {
    let x_units = Units::of(&x);
    let y_units = Units::of(&y);
    if collator.ascii_ducet {
        let fast = match (&x_units, &y_units) {
            (Units::Narrow(a), Units::Narrow(b)) => compare_ascii_with_ducet(a, b),
            (Units::Narrow(a), Units::Wide(b)) => compare_ascii_with_ducet(a, b),
            (Units::Wide(a), Units::Narrow(b)) => compare_ascii_with_ducet(a, b),
            (Units::Wide(a), Units::Wide(b)) => compare_ascii_with_ducet(a, b),
        };
        if let Some(order) = fast {
            return order;
        }
    }
    let a = x_units.utf16();
    let b = y_units.utf16();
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

/// `followedByNonLatinCharacter`: the unit after `index` exists and is outside Latin-1, so
/// it might combine with the unit at `index` (always false for Latin-1 strings).
fn followed_by_non_latin<T: Unit>(units: &[T], index: usize) -> bool {
    units.get(index + 1).is_some_and(|unit| unit.get() > 0xFF)
}

/// `compareASCIIWithUCADUCET`: the order of two strings when their ASCII prefix decides it
/// under the UCA DUCET, else `None`.
fn compare_ascii_with_ducet<A: Unit, B: Unit>(x: &[A], y: &[B]) -> Option<i32> {
    if x.len() == y.len() && x.iter().zip(y).all(|(a, b)| a.get() == b.get()) {
        return Some(icu::UCOL_EQUAL);
    }
    let common = x.len().min(y.len());
    for position in 0..common {
        let left = level1_weight(x[position].get());
        let right = level1_weight(y[position].get());
        if left == 0 || right == 0 {
            return None;
        }
        if left == right {
            continue;
        }
        if followed_by_non_latin(x, position) || followed_by_non_latin(y, position) {
            return None;
        }
        return Some(if left > right { icu::UCOL_GREATER } else { icu::UCOL_LESS });
    }
    if x.len() == y.len() {
        // `compareASCIIWithUCADUCETLevel3`: same primaries, so only Latin case differs.
        for (a, b) in x.iter().zip(y) {
            let left = ducet_level3_weight(a.get());
            let right = ducet_level3_weight(b.get());
            if left != right {
                return Some(if left > right { icu::UCOL_GREATER } else { icu::UCOL_LESS });
            }
        }
        return Some(icu::UCOL_EQUAL);
    }
    if x.len() > y.len() {
        return (level1_weight(x[y.len()].get()) != 0).then_some(icu::UCOL_GREATER);
    }
    (level1_weight(y[x.len()].get()) != 0).then_some(icu::UCOL_LESS)
}
