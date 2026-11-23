//! Locale identifiers and locale data shared by every `Intl` component: canonicalization
//! (JSC's `canonicalizeUnicodeLocaleID` and `isStructurallyValidLanguageTag`), the available
//! locale sets, the default locale, numbering systems, calendars and
//! `Intl.supportedValuesOf`'s lists.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::sync::LazyLock;

use abi::Value;
use objects::{MethodDef, PyResult, Rt};

use super::{arg, c_string, int, natives, rust, str_value, strings};

pub(super) static FUNCTIONS: &[MethodDef] = natives! {
    "canonicalizeLocale" => canonicalize_locale(tag);
    "bestAvailableLocale" => best_available_locale(kind, locale);
    "defaultLocale" => default_locale_native();
    "numberingSystemsForLocale" => numbering_systems_for_locale(locale);
    "defaultNumberingSystem" => default_numbering_system(locale);
    "defaultCalendar" => default_calendar(locale);
    "supportedValues" => supported_values(key);
    "versions" => versions();
};

// ---------------------------------------------------------------------------------------
// Structural validity (UTS 35 `unicode_locale_id`, as JSC's `LanguageTagParser` reads it).
// ---------------------------------------------------------------------------------------

fn alnum(text: &str) -> bool {
    text.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn alpha(text: &str) -> bool {
    text.bytes().all(|byte| byte.is_ascii_alphabetic())
}

/// `unicode_language_subtag = alpha{2,3} | alpha{5,8}`.
pub(super) fn is_language_subtag(text: &str) -> bool {
    (2..=8).contains(&text.len()) && text.len() != 4 && alpha(text)
}

/// `unicode_script_subtag = alpha{4}`.
pub(super) fn is_script_subtag(text: &str) -> bool {
    text.len() == 4 && alpha(text)
}

/// `unicode_region_subtag = alpha{2} | digit{3}`.
pub(super) fn is_region_subtag(text: &str) -> bool {
    (text.len() == 2 && alpha(text)) || (text.len() == 3 && text.bytes().all(|byte| byte.is_ascii_digit()))
}

/// `unicode_variant_subtag = alphanum{5,8} | digit alphanum{3}`.
pub(super) fn is_variant_subtag(text: &str) -> bool {
    ((5..=8).contains(&text.len()) && alnum(text))
        || (text.len() == 4 && text.as_bytes()[0].is_ascii_digit() && alnum(&text[1..]))
}

/// `type = alphanum{3,8} (sep alphanum{3,8})*` (a Unicode extension value).
pub(super) fn is_unicode_type(text: &str) -> bool {
    !text.is_empty() && text.split('-').all(|part| (3..=8).contains(&part.len()) && alnum(part))
}

/// Walks the `-`-separated subtags of a tag (empty subtags included, as JSC splits).
struct Parser<'a> {
    parts: Vec<&'a str>,
    index: usize,
}

impl<'a> Parser<'a> {
    fn new(tag: &'a str) -> Self {
        Self { parts: tag.split('-').collect(), index: 0 }
    }

    fn eos(&self) -> bool {
        self.index >= self.parts.len()
    }

    fn current(&self) -> &'a str {
        self.parts.get(self.index).copied().unwrap_or("")
    }

    /// Advances; whether a subtag remains.
    fn next(&mut self) -> bool {
        if self.eos() {
            return false;
        }
        self.index += 1;
        !self.eos()
    }

    fn language_id(&mut self) -> bool {
        if !is_language_subtag(self.current()) {
            return false;
        }
        if !self.next() {
            return true;
        }
        if is_script_subtag(self.current()) && !self.next() {
            return true;
        }
        if is_region_subtag(self.current()) && !self.next() {
            return true;
        }
        let mut variants = HashSet::new();
        loop {
            let current = self.current();
            if !is_variant_subtag(current) {
                return true;
            }
            if !variants.insert(current.to_ascii_lowercase()) {
                return false;
            }
            if !self.next() {
                return true;
            }
        }
    }

    fn unicode_extension(&mut self) -> bool {
        let is_attribute = |text: &str| (3..=8).contains(&text.len()) && alnum(text);
        let is_key = |text: &str| {
            let bytes = text.as_bytes();
            bytes.len() == 2 && bytes[0].is_ascii_alphanumeric() && bytes[1].is_ascii_alphabetic()
        };
        let mut found = false;
        if is_attribute(self.current()) {
            found = true;
            while is_attribute(self.current()) {
                if !self.next() {
                    return true;
                }
            }
        }
        if is_key(self.current()) {
            found = true;
            while is_key(self.current()) {
                if !self.next() {
                    return true;
                }
                while is_attribute(self.current()) {
                    if !self.next() {
                        return true;
                    }
                }
            }
        }
        found
    }

    fn transformed_extension(&mut self) -> bool {
        let is_tkey = |text: &str| {
            let bytes = text.as_bytes();
            bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1].is_ascii_digit()
        };
        let is_tvalue = |text: &str| (3..=8).contains(&text.len()) && alnum(text);
        let mut found = false;
        if is_language_subtag(self.current()) {
            found = true;
            if !self.language_id() {
                return false;
            }
            if self.eos() {
                return true;
            }
        }
        if is_tkey(self.current()) {
            found = true;
            while is_tkey(self.current()) {
                if !self.next() {
                    return false;
                }
                if !is_tvalue(self.current()) {
                    return false;
                }
                if !self.next() {
                    return true;
                }
                while is_tvalue(self.current()) {
                    if !self.next() {
                        return true;
                    }
                }
            }
        }
        found
    }

    /// `(sep alphanum{min,8})+`.
    fn values(&mut self, min: usize) -> bool {
        let valid = |text: &str| (min..=8).contains(&text.len()) && alnum(text);
        if !valid(self.current()) {
            return false;
        }
        loop {
            if !self.next() || !valid(self.current()) {
                return true;
            }
        }
    }

    fn extensions(&mut self) -> bool {
        let mut seen = [false; 36];
        loop {
            let current = self.current();
            if current.len() != 1 {
                return true;
            }
            let singleton = current.as_bytes()[0].to_ascii_lowercase();
            if !singleton.is_ascii_alphanumeric() {
                return true;
            }
            let slot = if singleton.is_ascii_digit() { singleton - b'0' } else { singleton - b'a' + 10 };
            if seen[usize::from(slot)] {
                return false;
            }
            seen[usize::from(slot)] = true;
            if !self.next() {
                return false;
            }
            let parsed = match singleton {
                b'u' => self.unicode_extension(),
                b't' => self.transformed_extension(),
                b'x' => return self.values(1),
                _ => self.values(2),
            };
            if !parsed {
                return false;
            }
            if self.eos() {
                return true;
            }
        }
    }
}

/// `IsStructurallyValidLanguageTag`.
pub(super) fn is_structurally_valid(tag: &str) -> bool {
    let mut parser = Parser::new(tag);
    if !parser.language_id() {
        return false;
    }
    if !parser.eos() && !parser.extensions() {
        return false;
    }
    parser.eos()
}

/// Whether `tag` is a `unicode_language_id` alone (no extensions), as `Intl.DisplayNames`
/// requires for `type: "language"`.
pub(super) fn is_language_id(tag: &str) -> bool {
    let mut parser = Parser::new(tag);
    parser.language_id() && parser.eos()
}

// ---------------------------------------------------------------------------------------
// Canonicalization.
// ---------------------------------------------------------------------------------------

/// The components of a Unicode extension (`-u-…`): leading attributes, then each key
/// followed by its value (multi-part values joined), as JSC's `unicodeExtensionComponents`.
fn extension_components(extension: &str) -> Vec<&str> {
    let bytes = extension.as_bytes();
    let length = bytes.len();
    if length < 3 {
        return Vec::new();
    }
    let mut subtags = Vec::new();
    let mut subtag_start = 3;
    let mut value_start = 3;
    let mut leading = true;
    for index in subtag_start..length {
        if bytes[index] == b'-' {
            if index - subtag_start == 2 {
                if subtag_start - value_start > 1 {
                    subtags.push(&extension[value_start..subtag_start - 1]);
                }
                subtags.push(&extension[subtag_start..index]);
                value_start = index + 1;
                leading = false;
            } else if leading {
                subtags.push(&extension[subtag_start..index]);
                value_start = index + 1;
            }
            subtag_start = index + 1;
        }
    }
    if length - subtag_start == 2 {
        if subtag_start - value_start > 1 {
            subtags.push(&extension[value_start..subtag_start - 1]);
        }
        value_start = subtag_start;
    }
    subtags.push(&extension[value_start..]);
    subtags
}

/// The span of the `-u-` extension in `locale`: its start and length up to the next
/// singleton.
pub(super) fn unicode_extension_span(locale: &str) -> Option<(usize, usize)> {
    let start = locale.find("-u-")?;
    let bytes = locale.as_bytes();
    let mut length = locale.len() - start;
    let mut end = start + 3;
    while end < locale.len() {
        match locale[end..].find('-') {
            None => break,
            Some(offset) => end += offset,
        }
        if end + 2 < locale.len() && bytes[end + 2] == b'-' {
            length = end - start;
            break;
        }
        end += 1;
    }
    Some((start, length))
}

/// JSC's `canonicalizeUnicodeExtensionsAfterICULocaleCanonicalization`: drops `true`
/// values from the Unicode extension ICU's tag still carries.
pub(super) fn drop_true_values(tag: &str) -> String {
    let Some((start, length)) = unicode_extension_span(tag) else {
        return tag.to_owned();
    };
    let mut out = String::from(&tag[..start + 2]);
    let subtags = extension_components(&tag[start..start + length]);
    let mut index = 0;
    while index < subtags.len() {
        let subtag = subtags[index];
        out.push('-');
        out.push_str(subtag);
        if subtag.len() != 2 {
            index += 1;
            continue;
        }
        let mut end = index + 1;
        while end < subtags.len() && subtags[end].len() != 2 {
            end += 1;
        }
        for value in &subtags[index + 1..end] {
            if *value != "true" {
                out.push('-');
                out.push_str(value);
            }
        }
        index = end;
    }
    out.push_str(&tag[start + length..]);
    out
}

/// `languageTagForLocaleID`: ICU's BCP 47 tag for a locale ID, `true` values dropped.
pub(super) fn language_tag_for_locale_id(locale_id: &CStr) -> Option<String> {
    let bytes = icu::fill_bytes(|buffer, capacity, status| {
        // SAFETY: `locale_id` is NUL-terminated; ICU writes at most `capacity` bytes.
        unsafe { icu::uloc_toLanguageTag(locale_id.as_ptr(), buffer, capacity, 0, status) }
    })
    .ok()?;
    Some(drop_true_values(&String::from_utf8_lossy(&bytes)))
}

/// ICU's locale ID for a language tag, when ICU parses the whole tag.
pub(super) fn locale_id_for_language_tag(tag: &str) -> Option<CString> {
    if tag.is_empty() {
        return None;
    }
    let tag_c = CString::new(tag).ok()?;
    let mut parsed = 0;
    let bytes = icu::fill_bytes(|buffer, capacity, status| {
        // SAFETY: NUL-terminated input; ICU writes at most `capacity` bytes and the length.
        unsafe { icu::uloc_forLanguageTag(tag_c.as_ptr(), buffer, capacity, &raw mut parsed, status) }
    })
    .ok()?;
    if parsed as usize != tag.len() {
        return None;
    }
    CString::new(bytes).ok()
}

/// `uloc_canonicalize` of a locale ID.
pub(super) fn canonicalize_locale_id(locale_id: &CStr) -> Option<CString> {
    let bytes = icu::fill_bytes(|buffer, capacity, status| {
        // SAFETY: NUL-terminated input; ICU writes at most `capacity` bytes.
        unsafe { icu::uloc_canonicalize(locale_id.as_ptr(), buffer, capacity, status) }
    })
    .ok()?;
    CString::new(bytes).ok()
}

/// `CanonicalizeUnicodeLocaleId` of a tag ICU accepts (no structural check).
pub(super) fn canonicalize_unicode_locale_id(tag: &str) -> Option<String> {
    let locale_id = locale_id_for_language_tag(tag)?;
    let canonical = canonicalize_locale_id(&locale_id)?;
    language_tag_for_locale_id(&canonical)
}

thread_local! {
    /// `IntlCache::canonicalizeUnicodeLocaleID`: up to 64 tags of at most 100 characters.
    static CANONICAL: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
}

/// A structurally valid tag's canonical form, or `None` (invalid, or ICU rejects it).
pub(super) fn canonical_tag(tag: &str) -> Option<String> {
    if !tag.is_ascii() || !is_structurally_valid(tag) {
        return None;
    }
    if tag.len() > 100 {
        return canonicalize_unicode_locale_id(tag);
    }
    if let Some(found) = CANONICAL.with_borrow(|cache| cache.get(tag).cloned()) {
        return Some(found);
    }
    let canonical = canonicalize_unicode_locale_id(tag)?;
    CANONICAL.with_borrow_mut(|cache| {
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(tag.to_owned(), canonical.clone());
    });
    Some(canonical)
}

/// `canonicalizeLocale(tag)`: the canonical tag, or `undefined` when `tag` is not a
/// structurally valid language tag ICU can canonicalize.
fn canonicalize_locale(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let tag = rust(rt, arg(args, 0))?;
    match canonical_tag(&tag) {
        Some(canonical) => str_value(rt, &canonical),
        None => Ok(Value::UNDEFINED),
    }
}

// ---------------------------------------------------------------------------------------
// Available locales and the default locale.
// ---------------------------------------------------------------------------------------

/// Builds a locale set from ICU's `count`/`get` pair, adding `xx-ZZ` for every `xx-Yyyy-ZZ`
/// (JSC's `addScriptlessLocaleIfNeeded`).
fn locale_set(count: unsafe extern "C" fn() -> i32, get: unsafe extern "C" fn(i32) -> *const core::ffi::c_char) -> HashSet<String> {
    let mut set = HashSet::new();
    // SAFETY: plain ICU queries.
    let total = unsafe { count() };
    for index in 0..total {
        // SAFETY: `index` is in range; ICU returns a static NUL-terminated ID.
        let id = unsafe { CStr::from_ptr(get(index)) };
        let Some(locale) = language_tag_for_locale_id(id) else { continue };
        if locale.is_empty() {
            continue;
        }
        if locale.len() >= 10 {
            let parts: Vec<&str> = locale.split('-').collect();
            if parts.len() == 3 && parts[1].len() == 4 && parts[2].len() <= 3 {
                set.insert(format!("{}-{}", parts[0], parts[2]));
            }
        }
        set.insert(locale);
    }
    set
}

/// The available locales of a component kind: 0 general (`uloc`), 1 collator, 2 segmenter.
pub(super) fn available_locales(kind: i32) -> &'static HashSet<String> {
    static GENERAL: LazyLock<HashSet<String>> = LazyLock::new(|| locale_set(icu::uloc_countAvailable, icu::uloc_getAvailable));
    static COLLATOR: LazyLock<HashSet<String>> = LazyLock::new(|| locale_set(icu::ucol_countAvailable, icu::ucol_getAvailable));
    static SEGMENTER: LazyLock<HashSet<String>> = LazyLock::new(|| locale_set(icu::ubrk_countAvailable, icu::ubrk_getAvailable));
    match kind {
        1 => &COLLATOR,
        2 => &SEGMENTER,
        _ => &GENERAL,
    }
}

/// `BestAvailableLocale`: the longest available prefix of `locale`.
pub(super) fn best_available(available: impl Fn(&str) -> bool, locale: &str) -> Option<String> {
    let mut candidate = locale;
    while !candidate.is_empty() {
        if available(candidate) {
            return Some(candidate.to_owned());
        }
        let mut position = candidate.rfind('-')?;
        if position >= 2 && candidate.as_bytes()[position - 2] == b'-' {
            position -= 2;
        }
        candidate = &candidate[..position];
    }
    None
}

/// `bestAvailableLocale(kind, locale)`: the match, or `undefined`.
fn best_available_locale(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let kind = int(rt, arg(args, 0))?;
    let locale = rust(rt, arg(args, 1))?;
    let set = available_locales(kind);
    match best_available(|candidate| set.contains(candidate), &locale) {
        Some(found) => str_value(rt, &found),
        None => Ok(Value::UNDEFINED),
    }
}

/// `DefaultLocale()`. Bun supplies no `defaultLanguage`, so JSC asks WTF's
/// `userPreferredLanguages`, which (Bun's JSCOnly port, on every OS) is `setlocale(LC_CTYPE,
/// nullptr)`; Bun never adopts the environment's locale, so that is the "C" locale, which WTF
/// reports as `en-US`.
pub(crate) fn default_locale() -> &'static str {
    static DEFAULT: LazyLock<String> = LazyLock::new(|| canonical_tag("en-US").unwrap_or_else(|| "en".to_owned()));
    &DEFAULT
}

fn default_locale_native(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    str_value(rt, default_locale())
}

// ---------------------------------------------------------------------------------------
// Numbering systems and calendars.
// ---------------------------------------------------------------------------------------

/// The name of a numbering system, closing it.
fn numbering_system_name(system: *mut icu::UNumberingSystem) -> Option<String> {
    // SAFETY: the caller hands over a live (or null) numbering system.
    let owned = unsafe { icu::Owned::new(system, icu::unumsys_close) };
    if owned.is_null() {
        return None;
    }
    // SAFETY: a live numbering system; its name is a static NUL-terminated string.
    let name = unsafe { icu::unumsys_getName(owned.get()) };
    if name.is_null() {
        return None;
    }
    // SAFETY: as above.
    Some(unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned())
}

/// The locale's default numbering system (`unumsys_open`).
pub(super) fn default_numbering_system_for(locale: &CStr) -> Option<String> {
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: NUL-terminated locale; ICU writes the status.
    let system = unsafe { icu::unumsys_open(locale.as_ptr(), &raw mut status) };
    numbering_system_name(system)
}

/// ICU's numbering systems, each with whether it is algorithmic, in ICU's order.
fn numbering_systems() -> &'static [(String, bool)] {
    static SYSTEMS: LazyLock<Vec<(String, bool)>> = LazyLock::new(|| {
        let mut status = icu::U_ZERO_ERROR;
        // SAFETY: ICU writes the status.
        let names = unsafe { icu::take_strings(icu::unumsys_openAvailableNames(&raw mut status)) }.unwrap_or_default();
        names
            .into_iter()
            .filter_map(|name| {
                let name_c = CString::new(name.clone()).ok()?;
                let mut status = icu::U_ZERO_ERROR;
                // SAFETY: NUL-terminated name; ICU writes the status.
                let system = unsafe { icu::unumsys_openByName(name_c.as_ptr(), &raw mut status) };
                // SAFETY: the system is owned here and closed by `Owned`.
                let owned = unsafe { icu::Owned::new(system, icu::unumsys_close) };
                if owned.is_null() {
                    return None;
                }
                // SAFETY: a live numbering system.
                let algorithmic = unsafe { icu::unumsys_isAlgorithmic(owned.get()) } != 0;
                Some((name, algorithmic))
            })
            .collect()
    });
    &SYSTEMS
}

/// `numberingSystemsForLocale(locale)`: the locale's default, then every non-algorithmic
/// system.
fn numbering_systems_for_locale(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let locale = c_string(rt, arg(args, 0))?;
    let mut out = vec![default_numbering_system_for(&locale).unwrap_or_else(|| "latn".to_owned())];
    out.extend(numbering_systems().iter().filter(|(_, algorithmic)| !algorithmic).map(|(name, _)| name.clone()));
    strings(rt, &out)
}

fn default_numbering_system(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let locale = c_string(rt, arg(args, 0))?;
    match default_numbering_system_for(&locale) {
        Some(name) => str_value(rt, &name),
        None => Ok(Value::UNDEFINED),
    }
}

/// ICU calendar keyword → BCP 47 (`mapICUCalendarKeywordToBCP47`).
pub(super) fn calendar_to_bcp47(calendar: &str) -> &str {
    match calendar {
        "gregorian" => "gregory",
        "ethiopic-amete-alem" => "ethioaa",
        other => other,
    }
}

/// The locale's default calendar (`defaultCalendarForLocale`).
pub(super) fn default_calendar_for(locale: &CStr) -> Option<String> {
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: static keyword, NUL-terminated locale; ICU writes the status.
    let values = unsafe { icu::ucal_getKeywordValuesForLocale(c"calendar".as_ptr(), locale.as_ptr(), 0, &raw mut status) };
    // SAFETY: the enumeration is handed over and closed.
    let values = unsafe { icu::take_strings(values) }.ok()?;
    values.first().map(|first| calendar_to_bcp47(first).to_owned())
}

fn default_calendar(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let locale = c_string(rt, arg(args, 0))?;
    match default_calendar_for(&locale) {
        Some(name) => str_value(rt, &name),
        None => Ok(Value::UNDEFINED),
    }
}

/// ICU collation keyword → BCP 47 (`mapICUCollationKeywordToBCP47`).
pub(super) fn collation_to_bcp47(collation: &str) -> &str {
    match collation {
        "dictionary" => "dict",
        "gb2312han" => "gb2312",
        "phonebook" => "phonebk",
        "traditional" => "trad",
        other => other,
    }
}

// ---------------------------------------------------------------------------------------
// `Intl.supportedValuesOf`.
// ---------------------------------------------------------------------------------------

/// `AvailableCalendars`: the canonical calendar types, sorted.
pub(super) const CALENDARS: &[&str] = &[
    "buddhist",
    "chinese",
    "coptic",
    "dangi",
    "ethioaa",
    "ethiopic",
    "gregory",
    "hebrew",
    "indian",
    "islamic-civil",
    "islamic-tbla",
    "islamic-umalqura",
    "iso8601",
    "japanese",
    "persian",
    "roc",
];

/// The sanctioned simple units (`simpleUnits`), sorted.
pub(super) const SIMPLE_UNITS: &[&str] = &[
    "acre", "bit", "byte", "celsius", "centimeter", "day", "degree", "fahrenheit", "fluid-ounce", "foot", "gallon",
    "gigabit", "gigabyte", "gram", "hectare", "hour", "inch", "kilobit", "kilobyte", "kilogram", "kilometer", "liter",
    "megabit", "megabyte", "meter", "microsecond", "mile", "mile-scandinavian", "milliliter", "millimeter",
    "millisecond", "minute", "month", "nanosecond", "ounce", "percent", "petabyte", "pound", "second", "stone",
    "terabit", "terabyte", "week", "yard", "year",
];

/// Sorts by code point and removes duplicates.
fn sorted(mut items: Vec<String>) -> Vec<String> {
    items.sort_unstable();
    items.dedup();
    items
}

fn collations() -> Option<Vec<String>> {
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: static keyword; ICU writes the status.
    let values = unsafe { icu::ucol_getKeywordValues(c"collation".as_ptr(), &raw mut status) };
    if icu::failure(status) {
        return None;
    }
    // SAFETY: the enumeration is handed over and closed.
    let values = unsafe { icu::take_strings(values) }.ok()?;
    let mut out = vec!["emoji".to_owned(), "eor".to_owned()];
    out.extend(
        values
            .iter()
            .filter(|value| *value != "standard" && *value != "search")
            .map(|value| collation_to_bcp47(value).to_owned()),
    );
    Some(sorted(out))
}

fn currencies() -> Option<Vec<String>> {
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: ICU writes the status.
    let values = unsafe { icu::ucurr_openISOCurrencies(icu::UCURR_ALL as u32, &raw mut status) };
    if icu::failure(status) {
        return None;
    }
    // SAFETY: the enumeration is handed over and closed.
    let values = unsafe { icu::take_strings(values) }.ok()?;
    let mut out = vec!["VES".to_owned(), "UYW".to_owned()];
    out.extend(values.into_iter().filter(|value| value != "EQE" && value != "LSM"));
    Some(sorted(out))
}

/// ICU's version and its Unicode version as dotted strings (`u_versionToString`), as Bun
/// reports them in `process.versions.icu` and `.unicode` (from the running library on macOS;
/// elsewhere the bundled ICU's, which is the one running).
pub(crate) fn icu_versions() -> (String, String) {
    let text = |get: unsafe extern "C" fn(*mut u8)| {
        let mut version = [0u8; 4];
        let mut buffer = [0 as core::ffi::c_char; 20];
        // SAFETY: `UVersionInfo` is four bytes; `U_MAX_VERSION_STRING_LENGTH` is 20.
        unsafe {
            get(version.as_mut_ptr());
            icu::u_versionToString(version.as_ptr(), buffer.as_mut_ptr());
            CStr::from_ptr(buffer.as_ptr()).to_string_lossy().into_owned()
        }
    };
    (text(icu::u_getVersion), text(icu::u_getUnicodeVersion))
}

/// `versions()`: `[icu, unicode]`, for `process.versions`.
fn versions(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let (icu, unicode) = icu_versions();
    strings(rt, &[icu, unicode])
}

/// `supportedValues(key)`: the sorted list for an `Intl.supportedValuesOf` key, `undefined`
/// for an unknown key, `null` when ICU fails to enumerate.
fn supported_values(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let key = rust(rt, arg(args, 0))?;
    let values: Option<Vec<String>> = match key.as_str() {
        "calendar" => Some(CALENDARS.iter().map(|&item| item.to_owned()).collect()),
        "collation" => collations(),
        "currency" => currencies(),
        "numberingSystem" => {
            let mut names: Vec<String> =
                numbering_systems().iter().filter(|(_, algorithmic)| !algorithmic).map(|(name, _)| name.clone()).collect();
            names.sort_unstable();
            Some(names)
        }
        "timeZone" => Some(super::time_zone::primary_identifiers()),
        "unit" => Some(SIMPLE_UNITS.iter().map(|&item| item.to_owned()).collect()),
        _ => return Ok(Value::UNDEFINED),
    };
    match values {
        Some(values) => strings(rt, &values),
        None => Ok(Value::NONE),
    }
}
