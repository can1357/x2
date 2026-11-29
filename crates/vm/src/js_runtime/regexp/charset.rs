//! Code point sets for `RegExp` classes: sorted inclusive ranges, the Unicode property
//! tables `\p{…}` names, and the case canonicalization of `RegExp`'s `Canonicalize`.

use std::collections::HashMap;
use std::sync::LazyLock;

use unicode::Category;

/// The largest code point.
pub(super) const MAX: u32 = 0x10_FFFF;

/// A set of code points (or code units): sorted, disjoint, non-adjacent inclusive ranges.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CharSet {
    ranges: Vec<(u32, u32)>,
}

impl CharSet {
    pub(super) const fn new() -> Self {
        Self { ranges: Vec::new() }
    }

    pub(super) fn from_ranges(mut ranges: Vec<(u32, u32)>) -> Self {
        ranges.sort_unstable();
        let mut out: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
        for (lo, hi) in ranges {
            match out.last_mut() {
                Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
                _ => out.push((lo, hi)),
            }
        }
        Self { ranges: out }
    }

    pub(super) fn single(c: u32) -> Self {
        Self { ranges: vec![(c, c)] }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    pub(super) fn ranges(&self) -> &[(u32, u32)] {
        &self.ranges
    }

    pub(super) fn contains(&self, c: u32) -> bool {
        self.ranges
            .binary_search_by(|&(lo, hi)| {
                if hi < c {
                    core::cmp::Ordering::Less
                } else if lo > c {
                    core::cmp::Ordering::Greater
                } else {
                    core::cmp::Ordering::Equal
                }
            })
            .is_ok()
    }

    pub(super) fn add_range(&mut self, lo: u32, hi: u32) {
        let mut ranges = core::mem::take(&mut self.ranges);
        ranges.push((lo, hi));
        *self = Self::from_ranges(ranges);
    }

    pub(super) fn union(&self, other: &Self) -> Self {
        let mut ranges = Vec::with_capacity(self.ranges.len() + other.ranges.len());
        ranges.extend_from_slice(&self.ranges);
        ranges.extend_from_slice(&other.ranges);
        Self::from_ranges(ranges)
    }

    pub(super) fn complement(&self) -> Self {
        let mut out = Vec::with_capacity(self.ranges.len() + 1);
        let mut next = 0u32;
        for &(lo, hi) in &self.ranges {
            if lo > next {
                out.push((next, lo - 1));
            }
            next = hi.saturating_add(1);
        }
        if next <= MAX && self.ranges.last().is_none_or(|&(_, hi)| hi < MAX) {
            out.push((next, MAX));
        }
        Self { ranges: out }
    }

    pub(super) fn intersect(&self, other: &Self) -> Self {
        let (mut i, mut j) = (0, 0);
        let mut out = Vec::new();
        while i < self.ranges.len() && j < other.ranges.len() {
            let (a, b) = (self.ranges[i], other.ranges[j]);
            let lo = a.0.max(b.0);
            let hi = a.1.min(b.1);
            if lo <= hi {
                out.push((lo, hi));
            }
            if a.1 < b.1 {
                i += 1;
            } else {
                j += 1;
            }
        }
        Self { ranges: out }
    }

    pub(super) fn subtract(&self, other: &Self) -> Self {
        self.intersect(&other.complement())
    }

    /// `MaybeSimpleCaseFolding`: every member replaced by its simple case folding.
    pub(super) fn fold(&self) -> Self {
        let changers = &folding().unicode_changers;
        let mut removed = Vec::new();
        let mut added = Vec::new();
        for &c in changers {
            if self.contains(c) {
                removed.push((c, c));
                added.push((simple_fold(c), simple_fold(c)));
            }
        }
        let mut out = self.subtract(&Self::from_ranges(removed));
        out = out.union(&Self::from_ranges(added));
        out
    }
}

/// `scf(c)`: the simple case folding. The database has the full folding; where that maps
/// to several code points the simple folding is the lowercase mapping if it folds alike.
pub(super) fn simple_fold(c: u32) -> u32 {
    if c < 0x80 {
        return if (0x41..=0x5A).contains(&c) { c + 32 } else { c };
    }
    if c > MAX || (0xD800..0xE000).contains(&c) {
        return c;
    }
    let full = unicode::casefold(c);
    if let [one] = full.as_slice() {
        return *one;
    }
    if let [lower] = unicode::lower(c).as_slice()
        && *lower != c
        && unicode::casefold(*lower).as_slice() == full.as_slice()
    {
        return *lower;
    }
    c
}

/// `Canonicalize(rer, ch)`: simple case folding for Unicode patterns, else the
/// single-unit uppercase that does not map a non-ASCII unit into ASCII.
pub(super) fn canonicalize(c: u32, unicode: bool) -> u32 {
    if unicode {
        return simple_fold(c);
    }
    if c < 0x80 {
        return if (0x61..=0x7A).contains(&c) { c - 32 } else { c };
    }
    if c > 0xFFFF || (0xD800..0xE000).contains(&c) {
        return c;
    }
    match unicode::upper(c).as_slice() {
        [upper] if (0x80..=0xFFFF).contains(upper) => *upper,
        _ => c,
    }
}

/// Per-mode inverse canonicalization: every code point whose canonical form differs from
/// itself, grouped by that form.
struct Folding {
    unicode: HashMap<u32, Vec<u32>>,
    legacy: HashMap<u32, Vec<u32>>,
    unicode_changers: Vec<u32>,
}

/// Case mappings end well below this bound (the last cased script is Adlam).
const CASED_END: u32 = 0x1_F000;

static FOLDING: LazyLock<Folding> = LazyLock::new(|| {
    let mut unicode = HashMap::<u32, Vec<u32>>::new();
    let mut legacy = HashMap::<u32, Vec<u32>>::new();
    let mut unicode_changers = Vec::new();
    for c in 0..CASED_END {
        if (0xD800..0xE000).contains(&c) {
            continue;
        }
        let folded = canonicalize(c, true);
        if folded != c {
            unicode.entry(folded).or_default().push(c);
            unicode_changers.push(c);
        }
        if c <= 0xFFFF {
            let upper = canonicalize(c, false);
            if upper != c {
                legacy.entry(upper).or_default().push(c);
            }
        }
    }
    Folding { unicode, legacy, unicode_changers }
});

fn folding() -> &'static Folding {
    &FOLDING
}

/// Whether some member `a` of `set` has `Canonicalize(a) == Canonicalize(c)`.
pub(super) fn contains_ignoring_case(set: &CharSet, c: u32, unicode: bool) -> bool {
    if set.contains(c) {
        return true;
    }
    let canonical = canonicalize(c, unicode);
    if canonical != c && canonicalize(canonical, unicode) == canonical && set.contains(canonical) {
        return true;
    }
    let table = if unicode { &folding().unicode } else { &folding().legacy };
    table
        .get(&canonical)
        .is_some_and(|members| members.iter().any(|&m| m != c && set.contains(m)))
}

/// `\d`.
pub(super) fn digits() -> CharSet {
    CharSet::from_ranges(vec![(0x30, 0x39)])
}

/// `\w`; with `extended` (Unicode, ignoring case) also the code points that fold into it.
pub(super) fn word(extended: bool) -> CharSet {
    let mut ranges = vec![(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)];
    if extended {
        ranges.push((0x17F, 0x17F));
        ranges.push((0x212A, 0x212A));
    }
    CharSet::from_ranges(ranges)
}

/// `\s`: `WhiteSpace` and `LineTerminator`.
pub(super) fn space() -> CharSet {
    CharSet::from_ranges(vec![
        (0x09, 0x0D),
        (0x20, 0x20),
        (0xA0, 0xA0),
        (0x1680, 0x1680),
        (0x2000, 0x200A),
        (0x2028, 0x2029),
        (0x202F, 0x202F),
        (0x205F, 0x205F),
        (0x3000, 0x3000),
        (0xFEFF, 0xFEFF),
    ])
}

/// Whether `c` is a `LineTerminator`.
pub(super) const fn is_line_terminator(c: u32) -> bool {
    matches!(c, 0x0A | 0x0D | 0x2028 | 0x2029)
}

/// The binary-property and general-category tables, computed in one pass over the runs of
/// code points that share a Unicode property record.
struct Properties {
    categories: Vec<CharSet>,
    lowercase: CharSet,
    uppercase: CharSet,
    cased: CharSet,
    case_ignorable: CharSet,
}

static PROPERTIES: LazyLock<Properties> = LazyLock::new(|| {
    let mut categories: Vec<Vec<(u32, u32)>> = vec![Vec::new(); 30];
    let mut flags: [Vec<(u32, u32)>; 4] = Default::default();
    let push = |ranges: &mut Vec<(u32, u32)>, first: u32, last: u32| match ranges.last_mut() {
        Some(prev) if prev.1 + 1 == first => prev.1 = last,
        _ => ranges.push((first, last)),
    };
    // A run's first code point answers every record property for the whole run.
    unicode::record_runs(|first, last| {
        push(&mut categories[unicode::category(first) as usize], first, last);
        for (index, test) in [
            unicode::islower as fn(u32) -> bool,
            unicode::isupper,
            unicode::is_cased,
            unicode::is_case_ignorable,
        ]
        .into_iter()
        .enumerate()
        {
            if test(first) {
                push(&mut flags[index], first, last);
            }
        }
    });
    let [lowercase, uppercase, cased, case_ignorable] = flags.map(|ranges| CharSet { ranges });
    Properties {
        categories: categories.into_iter().map(|ranges| CharSet { ranges }).collect(),
        lowercase,
        uppercase,
        cased,
        case_ignorable,
    }
});

fn properties() -> &'static Properties {
    &PROPERTIES
}

/// The general categories named by a `General_Category` value (long, short or alias).
fn category_group(value: &str) -> Option<&'static [Category]> {
    use Category::*;
    Some(match value {
        "Lu" | "Uppercase_Letter" => &[UppercaseLetter],
        "Ll" | "Lowercase_Letter" => &[LowercaseLetter],
        "Lt" | "Titlecase_Letter" => &[TitlecaseLetter],
        "LC" | "Cased_Letter" => &[UppercaseLetter, LowercaseLetter, TitlecaseLetter],
        "Lm" | "Modifier_Letter" => &[ModifierLetter],
        "Lo" | "Other_Letter" => &[OtherLetter],
        "L" | "Letter" => &[UppercaseLetter, LowercaseLetter, TitlecaseLetter, ModifierLetter, OtherLetter],
        "Mn" | "Nonspacing_Mark" => &[NonspacingMark],
        "Mc" | "Spacing_Mark" => &[SpacingMark],
        "Me" | "Enclosing_Mark" => &[EnclosingMark],
        "M" | "Mark" | "Combining_Mark" => &[NonspacingMark, SpacingMark, EnclosingMark],
        "Nd" | "Decimal_Number" | "digit" => &[DecimalNumber],
        "Nl" | "Letter_Number" => &[LetterNumber],
        "No" | "Other_Number" => &[OtherNumber],
        "N" | "Number" => &[DecimalNumber, LetterNumber, OtherNumber],
        "Pc" | "Connector_Punctuation" => &[ConnectorPunctuation],
        "Pd" | "Dash_Punctuation" => &[DashPunctuation],
        "Ps" | "Open_Punctuation" => &[OpenPunctuation],
        "Pe" | "Close_Punctuation" => &[ClosePunctuation],
        "Pi" | "Initial_Punctuation" => &[InitialPunctuation],
        "Pf" | "Final_Punctuation" => &[FinalPunctuation],
        "Po" | "Other_Punctuation" => &[OtherPunctuation],
        "P" | "Punctuation" | "punct" => &[
            ConnectorPunctuation,
            DashPunctuation,
            OpenPunctuation,
            ClosePunctuation,
            InitialPunctuation,
            FinalPunctuation,
            OtherPunctuation,
        ],
        "Sm" | "Math_Symbol" => &[MathSymbol],
        "Sc" | "Currency_Symbol" => &[CurrencySymbol],
        "Sk" | "Modifier_Symbol" => &[ModifierSymbol],
        "So" | "Other_Symbol" => &[OtherSymbol],
        "S" | "Symbol" => &[MathSymbol, CurrencySymbol, ModifierSymbol, OtherSymbol],
        "Zs" | "Space_Separator" => &[SpaceSeparator],
        "Zl" | "Line_Separator" => &[LineSeparator],
        "Zp" | "Paragraph_Separator" => &[ParagraphSeparator],
        "Z" | "Separator" => &[SpaceSeparator, LineSeparator, ParagraphSeparator],
        "Cc" | "Control" | "cntrl" => &[Control],
        "Cf" | "Format" => &[Format],
        "Cs" | "Surrogate" => &[Surrogate],
        "Co" | "Private_Use" => &[PrivateUse],
        "Cn" | "Unassigned" => &[Unassigned],
        "C" | "Other" => &[Control, Format, Surrogate, PrivateUse, Unassigned],
        _ => return None,
    })
}

fn categories(group: &[Category]) -> CharSet {
    let tables = &properties().categories;
    group
        .iter()
        .fold(CharSet::new(), |set, &category| set.union(&tables[category as usize]))
}

/// ICU's script data, converted directly to matcher ranges without scanning every scalar.
fn script_property(property: i32, value: &str) -> Option<CharSet> {
    use std::ffi::{CStr, CString};

    let alias = CString::new(value).ok()?;
    // SAFETY: `alias` is NUL-terminated; ICU returns static names and owns no Rust memory.
    let script = unsafe { icu::u_getPropertyValueEnum(icu::UCHAR_SCRIPT, alias.as_ptr()) };
    if script < 0 {
        return None;
    }
    // ICU looks up aliases loosely. ECMAScript accepts only their exact Unicode spellings,
    // including historical aliases after the short and long forms (e.g. Qaai and Qaac).
    for choice in 0.. {
        // SAFETY: returns a static NUL-terminated alias or null for an out-of-range choice.
        let name = unsafe { icu::u_getPropertyValueName(icu::UCHAR_SCRIPT, script, choice) };
        if name.is_null() {
            return None;
        }
        if unsafe { CStr::from_ptr(name) } == alias.as_c_str() {
            break;
        }
    }

    icu_property(property, script)
}

fn icu_property(property: i32, value: i32) -> Option<CharSet> {
    icu_contents(property, value).map(|(set, _)| set)
}

/// The seven binary Unicode properties of strings allowed by ES `v` patterns.
/// Property numbers are UProperty values from ICU's unicode/uchar.h.
pub(super) fn string_property(name: &str) -> Option<(CharSet, Vec<Vec<u32>>)> {
    let property = match name {
        "Basic_Emoji" => 65,
        "Emoji_Keycap_Sequence" => 66,
        "RGI_Emoji_Modifier_Sequence" => 67,
        "RGI_Emoji_Flag_Sequence" => 68,
        "RGI_Emoji_Tag_Sequence" => 69,
        "RGI_Emoji_ZWJ_Sequence" => 70,
        "RGI_Emoji" => 71,
        _ => return None,
    };
    icu_contents(property, 1)
}

fn icu_contents(property: i32, value: i32) -> Option<(CharSet, Vec<Vec<u32>>)> {
    // SAFETY: the USet is owned for the whole enumeration; ICU writes at most the supplied
    // capacity. A too-small string buffer is resized to the required length and retried.
    unsafe {
        let set = icu::Owned::new(icu::uset_openEmpty(), icu::uset_close);
        if set.is_null() {
            return None;
        }
        let mut status = icu::U_ZERO_ERROR;
        icu::uset_applyIntPropertyValue(set.get(), property, value, &mut status);
        let count = icu::uset_getItemCount(set.get());
        // ICU also names ISO 15924 codes not used as Unicode scripts (e.g. Hans and Jpan).
        if icu::failure(status) || count == 0 {
            return None;
        }
        let mut ranges = Vec::new();
        let mut strings = Vec::new();
        let mut buf = Vec::<u16>::new();
        for index in 0..count {
            let (mut lo, mut hi) = (0, 0);
            let mut get = |buf: &mut [u16], status: &mut _| {
                icu::uset_getItem(set.get(), index, &mut lo, &mut hi, buf.as_mut_ptr(), buf.len() as i32, status)
            };
            let mut len = get(&mut buf, &mut status);
            if status == icu::U_BUFFER_OVERFLOW_ERROR {
                buf.resize(len as usize, 0);
                status = icu::U_ZERO_ERROR;
                len = get(&mut buf, &mut status);
            }
            if icu::failure(status) || len < 0 {
                return None;
            }
            if len == 0 {
                ranges.push((lo as u32, hi as u32));
            } else {
                strings.push(char::decode_utf16(buf[..len as usize].iter().copied())
                    .map(|c| u32::from(c.expect("Unicode property string is valid UTF-16"))).collect());
            }
        }
        Some((CharSet { ranges }, strings))
    }
}

/// The code points of `\p{name}` / `\p{name=value}`, or `None` for an unknown property.
pub(super) fn property(name: &str, value: Option<&str>) -> Option<CharSet> {
    if let Some(value) = value {
        return match name {
            "General_Category" | "gc" => category_group(value).map(categories),
            "Script" | "sc" => script_property(icu::UCHAR_SCRIPT, value),
            "Script_Extensions" | "scx" => script_property(icu::UCHAR_SCRIPT_EXTENSIONS, value),
            _ => None,
        };
    }
    if let Some(group) = category_group(name) {
        return Some(categories(group));
    }
    Some(match name {
        "Any" => CharSet::from_ranges(vec![(0, MAX)]),
        "ASCII" => CharSet::from_ranges(vec![(0, 0x7F)]),
        "Assigned" => categories(&[Category::Unassigned]).complement(),
        "Lowercase" | "Lower" => properties().lowercase.clone(),
        "Uppercase" | "Upper" => properties().uppercase.clone(),
        "Cased" => properties().cased.clone(),
        "Case_Ignorable" | "CI" => properties().case_ignorable.clone(),
        "ASCII_Hex_Digit" | "AHex" => CharSet::from_ranges(vec![(0x30, 0x39), (0x41, 0x46), (0x61, 0x66)]),
        "Hex_Digit" | "Hex" => CharSet::from_ranges(vec![
            (0x30, 0x39),
            (0x41, 0x46),
            (0x61, 0x66),
            (0xFF10, 0xFF19),
            (0xFF21, 0xFF26),
            (0xFF41, 0xFF46),
        ]),
        "White_Space" | "space" => CharSet::from_ranges(vec![
            (0x09, 0x0D),
            (0x20, 0x20),
            (0x85, 0x85),
            (0xA0, 0xA0),
            (0x1680, 0x1680),
            (0x2000, 0x200A),
            (0x2028, 0x2029),
            (0x202F, 0x202F),
            (0x205F, 0x205F),
            (0x3000, 0x3000),
        ]),
        _ => return icu_binary(name).and_then(|property| icu_property(property, 1)),
    })
}

/// The ICU `UProperty` number (unicode/uchar.h) of an ECMAScript binary property, by long or
/// short name. `property` answers the rest of ECMA-262's table (`ASCII`, `Any`, `Assigned`,
/// the case properties, `Hex_Digit`, `White_Space`) from local tables.
fn icu_binary(name: &str) -> Option<i32> {
    Some(match name {
        "Alphabetic" | "Alpha" => 0,
        "Bidi_Control" | "Bidi_C" => 2,
        "Bidi_Mirrored" | "Bidi_M" => 3,
        "Dash" => 4,
        "Default_Ignorable_Code_Point" | "DI" => 5,
        "Deprecated" | "Dep" => 6,
        "Diacritic" | "Dia" => 7,
        "Extender" | "Ext" => 8,
        "Grapheme_Base" | "Gr_Base" => 10,
        "Grapheme_Extend" | "Gr_Ext" => 11,
        "ID_Continue" | "IDC" => 15,
        "ID_Start" | "IDS" => 16,
        "Ideographic" | "Ideo" => 17,
        "IDS_Binary_Operator" | "IDSB" => 18,
        "IDS_Trinary_Operator" | "IDST" => 19,
        "Join_Control" | "Join_C" => 20,
        "Logical_Order_Exception" | "LOE" => 21,
        "Math" => 23,
        "Noncharacter_Code_Point" | "NChar" => 24,
        "Quotation_Mark" | "QMark" => 25,
        "Radical" => 26,
        "Soft_Dotted" | "SD" => 27,
        "Terminal_Punctuation" | "Term" => 28,
        "Unified_Ideograph" | "UIdeo" => 29,
        "XID_Continue" | "XIDC" => 32,
        "XID_Start" | "XIDS" => 33,
        "Sentence_Terminal" | "STerm" => 35,
        "Variation_Selector" | "VS" => 36,
        "Pattern_Syntax" | "Pat_Syn" => 42,
        "Pattern_White_Space" | "Pat_WS" => 43,
        "Changes_When_Lowercased" | "CWL" => 51,
        "Changes_When_Uppercased" | "CWU" => 52,
        "Changes_When_Titlecased" | "CWT" => 53,
        "Changes_When_Casefolded" | "CWCF" => 54,
        "Changes_When_Casemapped" | "CWCM" => 55,
        "Changes_When_NFKC_Casefolded" | "CWKCF" => 56,
        "Emoji" => 57,
        "Emoji_Presentation" | "EPres" => 58,
        "Emoji_Modifier" | "EMod" => 59,
        "Emoji_Modifier_Base" | "EBase" => 60,
        "Emoji_Component" | "EComp" => 61,
        "Regional_Indicator" | "RI" => 62,
        "Extended_Pictographic" | "ExtPict" => 64,
        _ => return None,
    })
}
