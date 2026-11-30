//! `CPython` 3.15.2 Unicode properties, including surrogate code points.
//!
//! The database is Unicode 17.0.0, not the host Rust Unicode database. Every
//! code-point argument must be in `0..=0x10_FFFF`; out-of-range inputs panic.
//! Full case mappings are context-free: callers implement final sigma in
//! `str.lower` with [`is_cased`] and [`is_case_ignorable`].
//!
//! Regenerate deterministically with the reference interpreter:
//! `python3.15 crates/unicode/generate.py` (requires `CPython` 3.15.2).
//! An optional `--ucd /path/to/UCD.zip` avoids downloading the hash-pinned UCD.
//! Properties use shared 256-code-point blocks and fixed-width records; names
//! use lexical front coding in blocks of 16, plus a code-point trie. Hangul
//! and hexadecimal derived names are computed (the generator keeps a per-range
//! flag for ranges `CPython` resolves but never names; Unicode 17.0.0 has none).
//! All lookups and returned names avoid allocation.
//!
//! Generated checksums use FNV-1a-64 (offset 14695981039346656037, multiplier
//! 1099511628211, wrapping arithmetic), concatenating answers in code-point
//! order. Categories, bidi classes and widths are one-byte indices in the
//! ordered lists in `generate.py`; booleans are one byte. Optional decimal/digit use 255 for
//! absence; fractions are little-endian i64/u64, with (0,0) for absence;
//! mappings are a one-byte length followed by little-endian u32 values;
//! ASCII strings are NUL-terminated, with the empty string for absent names.
//! Reverse checksums concatenate little-endian resolved u32 values, canonical
//! names in code-point order followed by lexically sorted aliases. Sequences
//! use mapping encoding and lexical name order.
//!
//! Records are 15 bytes: category, bidi, width, combining class, a little-endian
//! u16 of flags (bit 14 mirrored), decimal, digit, a u16 numeric index, a u32
//! decomposition offset and `CPython`'s normalization quick-check byte (two bits
//! each for NFD, NFKD, NFC, NFKC at shifts 0, 2, 4, 6: 0 yes, 1 maybe, 2 no).
//!
//! [`ucd_3_2_0`] is the Unicode 3.2.0 view `CPython` keeps for IDNA
//! (`unicodedata.ucd_3_2_0`). It has its own two-stage index whose 256-entry
//! blocks share one block store with the current index, and its records live
//! in the same record table, so it costs only the blocks and records in which
//! 3.2.0 differs. [`normalization`] implements `CPython`'s exact NFC/NFD/NFKC/NFKD
//! algorithms for both views over the primary-composite table.
//!
//! [`grapheme`] holds the 3.15 additions: blocks, grapheme-cluster and XID
//! properties, and extended grapheme cluster segmentation.
//!
//! Binary table sizes: shared properties (both indices, blocks, records and
//! ASCII) 491,480 bytes; compositions 16,320; numeric fractions 2,320;
//! decompositions 227,726; lower/upper/title/fold maps 25,296/26,860/25,619/26,945;
//! compressed names and indices 560,260; grapheme/XID trie 91,136. Generated
//! Rust metadata (including reference checksums, sequence names, block ranges
//! and the 3.2.0 numeric and normalization corrections) occupies 55,313 source
//! bytes; total generated files occupy 1,549,275 bytes.

use std::str;

pub mod grapheme;
mod names;
pub mod normalization;
mod tables;
pub mod ucd_3_2_0;

pub use grapheme::{
    GraphemeClusterBreak, IndicConjunctBreak, block, extended_pictographic, grapheme_cluster_break,
    indic_conjunct_break, is_xid_continue, is_xid_start,
};
pub use names::{Name, lookup, lookup_canonical, name, named_sequence};

/// The Unicode database version used by this crate.
pub const UNICODE_VERSION: &str = tables::VERSION;

/// A Unicode general category, in the generated database's canonical order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Category {
    /// Cn: unassigned code point.
    Unassigned,
    /// Lu: uppercase letter.
    UppercaseLetter,
    /// Ll: lowercase letter.
    LowercaseLetter,
    /// Lt: titlecase letter.
    TitlecaseLetter,
    /// Lm: modifier letter.
    ModifierLetter,
    /// Lo: other letter.
    OtherLetter,
    /// Mn: nonspacing mark.
    NonspacingMark,
    /// Mc: spacing combining mark.
    SpacingMark,
    /// Me: enclosing mark.
    EnclosingMark,
    /// Nd: decimal digit number.
    DecimalNumber,
    /// Nl: letter number.
    LetterNumber,
    /// No: other number.
    OtherNumber,
    /// Pc: connector punctuation.
    ConnectorPunctuation,
    /// Pd: dash punctuation.
    DashPunctuation,
    /// Ps: opening punctuation.
    OpenPunctuation,
    /// Pe: closing punctuation.
    ClosePunctuation,
    /// Pi: initial quotation punctuation.
    InitialPunctuation,
    /// Pf: final quotation punctuation.
    FinalPunctuation,
    /// Po: other punctuation.
    OtherPunctuation,
    /// Sm: mathematical symbol.
    MathSymbol,
    /// Sc: currency symbol.
    CurrencySymbol,
    /// Sk: modifier symbol.
    ModifierSymbol,
    /// So: other symbol.
    OtherSymbol,
    /// Zs: space separator.
    SpaceSeparator,
    /// Zl: line separator.
    LineSeparator,
    /// Zp: paragraph separator.
    ParagraphSeparator,
    /// Cc: control character.
    Control,
    /// Cf: format character.
    Format,
    /// Cs: surrogate code point.
    Surrogate,
    /// Co: private-use code point.
    PrivateUse,
}

const CATEGORIES: [Category; 30] = [
    Category::Unassigned,
    Category::UppercaseLetter,
    Category::LowercaseLetter,
    Category::TitlecaseLetter,
    Category::ModifierLetter,
    Category::OtherLetter,
    Category::NonspacingMark,
    Category::SpacingMark,
    Category::EnclosingMark,
    Category::DecimalNumber,
    Category::LetterNumber,
    Category::OtherNumber,
    Category::ConnectorPunctuation,
    Category::DashPunctuation,
    Category::OpenPunctuation,
    Category::ClosePunctuation,
    Category::InitialPunctuation,
    Category::FinalPunctuation,
    Category::OtherPunctuation,
    Category::MathSymbol,
    Category::CurrencySymbol,
    Category::ModifierSymbol,
    Category::OtherSymbol,
    Category::SpaceSeparator,
    Category::LineSeparator,
    Category::ParagraphSeparator,
    Category::Control,
    Category::Format,
    Category::Surrogate,
    Category::PrivateUse,
];
const CATEGORY_CODES: [&str; 30] = [
    "Cn", "Lu", "Ll", "Lt", "Lm", "Lo", "Mn", "Mc", "Me", "Nd", "Nl", "No", "Pc", "Pd", "Ps", "Pe",
    "Pi", "Pf", "Po", "Sm", "Sc", "Sk", "So", "Zs", "Zl", "Zp", "Cc", "Cf", "Cs", "Co",
];
const BIDI: [&str; 24] = [
    "", "L", "R", "AL", "EN", "ES", "ET", "AN", "CS", "NSM", "BN", "B", "S", "WS", "ON", "LRE",
    "LRO", "RLE", "RLO", "PDF", "LRI", "RLI", "FSI", "PDI",
];
const WIDTH: [&str; 6] = ["N", "Na", "A", "H", "W", "F"];

impl Category {
    /// Return the two-letter Unicode general-category code.
    pub const fn as_str(self) -> &'static str {
        CATEGORY_CODES[self as usize]
    }
}

/// An exact, reduced Unicode numeric value with a positive denominator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rational {
    /// The signed numerator.
    pub numerator: i64,
    /// The positive denominator.
    pub denominator: u64,
}

/// An allocation-free full case mapping of one to three code points.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaseMapping {
    values: [u32; 3],
    length: u8,
}

impl CaseMapping {
    /// Borrow the mapped code points, including identity mappings.
    pub fn as_slice(&self) -> &[u32] {
        &self.values[..usize::from(self.length)]
    }
}

pub(crate) const fn u16_at(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([data[offset], data[offset + 1]])
}

pub(crate) const fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

pub(crate) fn trie(cp: u32, index: &[u8], blocks: &[u8]) -> usize {
    assert!(cp <= 0x10_FFFF, "code point out of range");
    let block = usize::from(u16_at(index, (cp as usize >> 8) * 2));
    usize::from(u16_at(blocks, (block * 256 + (cp as usize & 255)) * 2))
}

/// Bytes per shared property record.
const RECORD: usize = 15;
static RECORDS: &[u8] = include_bytes!("tables/records.bin");
static PROPERTY_BLOCKS: &[u8] = include_bytes!("tables/properties_blocks.bin");

fn record_at(id: usize) -> &'static [u8] {
    &RECORDS[id * RECORD..id * RECORD + RECORD]
}

fn record(cp: u32) -> &'static [u8] {
    if cp < 128 {
        let offset = cp as usize * RECORD;
        return &include_bytes!("tables/ascii.bin")[offset..offset + RECORD];
    }
    record_at(trie(
        cp,
        include_bytes!("tables/properties_index.bin"),
        PROPERTY_BLOCKS,
    ))
}

/// The Unicode 3.2.0 record of `cp`, in the shared record format.
pub(crate) fn record_3_2_0(cp: u32) -> &'static [u8] {
    record_at(trie(
        cp,
        include_bytes!("tables/properties_3_2_0_index.bin"),
        PROPERTY_BLOCKS,
    ))
}

fn flag(cp: u32, bit: u32) -> bool {
    u16_at(record(cp), 4) & (1 << bit) != 0
}

pub(crate) const fn category_of(record: &[u8]) -> Category {
    CATEGORIES[record[0] as usize]
}

pub(crate) const fn bidirectional_of(record: &[u8]) -> &'static str {
    BIDI[record[1] as usize]
}

pub(crate) const fn east_asian_width_of(record: &[u8]) -> &'static str {
    WIDTH[record[2] as usize]
}

pub(crate) const fn mirrored_of(record: &[u8]) -> bool {
    u16_at(record, 4) & (1 << 14) != 0
}

pub(crate) const fn decimal_of(record: &[u8]) -> Option<u8> {
    if record[6] == 255 {
        None
    } else {
        Some(record[6])
    }
}

pub(crate) const fn digit_of(record: &[u8]) -> Option<u8> {
    if record[7] == 255 {
        None
    } else {
        Some(record[7])
    }
}

pub(crate) fn decomposition_of(record: &[u8]) -> &'static str {
    let offset = u32_at(record, 10) as usize;
    let tail = &include_bytes!("tables/decomposition.bin")[offset..];
    let end = tail
        .iter()
        .position(|&byte| byte == 0)
        .expect("generated terminator");
    str::from_utf8(&tail[..end]).expect("generated ASCII decomposition")
}

/// The quick-check byte of `cp` (see the crate documentation for its layout).
pub(crate) fn quick_check_of(cp: u32) -> u8 {
    record(cp)[14]
}

/// Return `unicodedata.category(chr(cp))`.
pub fn category(cp: u32) -> Category {
    category_of(record(cp))
}

/// Calls `visit(first, last)` for consecutive runs of code points that share one property
/// record, in code-point order, covering `0..=0x10_FFFF`.
///
/// Every record property of a run's members (category, bidi class, the `str` predicates, case
/// flags) equals that of `first`. Walks the shared 256-code-point blocks, so whole-range
/// property tables need not look up every code point. Runs are not always maximal: code points
/// below 128 are runs of their own.
pub fn record_runs(mut visit: impl FnMut(u32, u32)) {
    // The ASCII fast path of `record` reads its own table.
    for cp in 0..128 {
        visit(cp, cp);
    }
    let index = include_bytes!("tables/properties_index.bin");
    let id_at = |block: usize, low: usize| u16_at(PROPERTY_BLOCKS, (block * 256 + low) * 2);
    // Per block id: the record id all 256 entries share, if they do (found on first use).
    let mut uniform: Vec<Option<Option<u16>>> = Vec::new();
    let mut first = 128;
    let mut current = id_at(usize::from(u16_at(index, 0)), 128);
    for chunk in 0..=(0x10_FFFF_usize >> 8) {
        let block = usize::from(u16_at(index, chunk * 2));
        let base = (chunk << 8) as u32;
        if uniform.len() <= block {
            uniform.resize(block + 1, None);
        }
        let whole = *uniform[block].get_or_insert_with(|| {
            let id = id_at(block, 0);
            (1..256).all(|low| id_at(block, low) == id).then_some(id)
        });
        if chunk != 0
            && let Some(id) = whole
        {
            if id != current {
                visit(first, base - 1);
                (first, current) = (base, id);
            }
            continue;
        }
        for low in if chunk == 0 { 128 } else { 0 }..256 {
            let id = id_at(block, low);
            if id != current {
                let cp = base + low as u32;
                visit(first, cp - 1);
                (first, current) = (cp, id);
            }
        }
    }
    visit(first, 0x10_FFFF);
}

/// Return the bidirectional class, or the empty string for undefined classes.
pub fn bidirectional(cp: u32) -> &'static str {
    bidirectional_of(record(cp))
}

/// Return the East Asian width abbreviation, including unassigned characters.
pub fn east_asian_width(cp: u32) -> &'static str {
    east_asian_width_of(record(cp))
}

/// Return the canonical combining class.
pub fn combining(cp: u32) -> u8 {
    record(cp)[3]
}

/// Return whether the character has the mirrored property.
pub fn mirrored(cp: u32) -> bool {
    flag(cp, 14)
}

/// Return the decomposition in `unicodedata.decomposition` string format.
pub fn decomposition(cp: u32) -> &'static str {
    decomposition_of(record(cp))
}

macro_rules! predicate {
    ($name:ident, $bit:literal, $doc:literal) => {
        #[doc = $doc]
        pub fn $name(cp: u32) -> bool {
            flag(cp, $bit)
        }
    };
}
predicate!(
    isalpha,
    0,
    "Return the single-character `str.isalpha` predicate."
);
predicate!(
    isdecimal,
    1,
    "Return the single-character `str.isdecimal` predicate."
);
predicate!(
    isdigit,
    2,
    "Return the single-character `str.isdigit` predicate."
);
predicate!(
    isnumeric,
    3,
    "Return the single-character `str.isnumeric` predicate."
);
predicate!(
    isalnum,
    4,
    "Return the single-character `str.isalnum` predicate."
);
predicate!(
    isspace,
    5,
    "Return the single-character `str.isspace` predicate."
);
predicate!(
    isprintable,
    6,
    "Return the single-character `str.isprintable` predicate used by repr."
);
predicate!(
    islower,
    7,
    "Return the Unicode Lowercase property used by `str.islower`."
);
predicate!(
    isupper,
    8,
    "Return the Unicode Uppercase property used by `str.isupper`."
);
predicate!(
    istitle,
    9,
    "Return single-character `str.istitle` (uppercase or titlecase)."
);
predicate!(
    is_cased,
    10,
    "Return the Cased property used by contextual casing."
);
predicate!(
    is_case_ignorable,
    11,
    "Return `Case_Ignorable`, including cased ignorable characters."
);
predicate!(
    is_linebreak,
    12,
    "Return membership in Python's `str.splitlines` boundary set."
);
predicate!(
    is_whitespace,
    13,
    "Return the whitespace set used by argument-free split and strip."
);

/// Return the `Titlecase_Letter` property, distinct from single-character istitle.
pub fn is_titlecase(cp: u32) -> bool {
    category(cp) == Category::TitlecaseLetter
}

/// Return the optional decimal value.
pub fn decimal(cp: u32) -> Option<u8> {
    decimal_of(record(cp))
}

/// Return the optional digit value, including non-decimal digits.
pub fn digit(cp: u32) -> Option<u8> {
    digit_of(record(cp))
}

/// Return the optional exact numeric value.
pub fn numeric(cp: u32) -> Option<Rational> {
    numeric_of(record(cp))
}

impl Rational {
    /// Return the value as `CPython`'s `unicodedata.numeric` double.
    pub const fn to_f64(self) -> f64 {
        self.numerator as f64 / self.denominator as f64
    }
}

pub(crate) fn numeric_of(record: &[u8]) -> Option<Rational> {
    let id = usize::from(u16_at(record, 8));
    if id == 0 {
        return None;
    }
    let data = &include_bytes!("tables/numeric.bin")[id * 16..id * 16 + 16];
    Some(Rational {
        numerator: i64::from_le_bytes(data[..8].try_into().expect("eight-byte numerator")),
        denominator: u64::from_le_bytes(data[8..].try_into().expect("eight-byte denominator")),
    })
}

fn mapping(cp: u32, data: &[u8], ascii_start: u32, ascii_end: u32, ascii_xor: u32) -> CaseMapping {
    assert!(cp <= 0x10_FFFF, "code point out of range");
    if cp < 128 {
        let value = if (ascii_start..=ascii_end).contains(&cp) {
            cp ^ ascii_xor
        } else {
            cp
        };
        return CaseMapping {
            values: [value, 0, 0],
            length: 1,
        };
    }
    let mut low = 0;
    let mut high = data.len() / 17;
    while low < high {
        let middle = low + (high - low) / 2;
        let offset = middle * 17;
        match u32_at(data, offset).cmp(&cp) {
            std::cmp::Ordering::Less => low = middle + 1,
            std::cmp::Ordering::Greater => high = middle,
            std::cmp::Ordering::Equal => {
                return CaseMapping {
                    length: data[offset + 4],
                    values: [
                        u32_at(data, offset + 5),
                        u32_at(data, offset + 9),
                        u32_at(data, offset + 13),
                    ],
                };
            }
        }
    }
    CaseMapping {
        values: [cp, 0, 0],
        length: 1,
    }
}

/// Return the full context-free lowercase mapping (before final-sigma handling).
pub fn lower(cp: u32) -> CaseMapping {
    mapping(cp, include_bytes!("tables/lower.bin"), 65, 90, 32)
}

/// Return the full uppercase mapping.
pub fn upper(cp: u32) -> CaseMapping {
    mapping(cp, include_bytes!("tables/upper.bin"), 97, 122, 32)
}

/// Return the full single-character titlecase mapping.
pub fn title(cp: u32) -> CaseMapping {
    mapping(cp, include_bytes!("tables/title.bin"), 97, 122, 32)
}

/// Return the full default case-folding mapping.
pub fn casefold(cp: u32) -> CaseMapping {
    mapping(cp, include_bytes!("tables/casefold.bin"), 65, 90, 32)
}

/// The non-ASCII code points with an entry in a mapping table, ascending.
fn mapped(data: &'static [u8]) -> impl Iterator<Item = u32> {
    data.chunks_exact(17)
        .map(|entry| u32_at(entry, 0))
        .filter(|&cp| cp >= 128)
}

/// The non-ASCII code points [`lower`] can map to something else, ascending: it maps every
/// other code point of 128 and above to itself. Whole-range case tables enumerate these
/// instead of looking up every code point.
pub fn lower_mapped() -> impl Iterator<Item = u32> {
    mapped(include_bytes!("tables/lower.bin"))
}

/// The non-ASCII code points [`upper`] can map to something else, ascending (as
/// [`lower_mapped`]).
pub fn upper_mapped() -> impl Iterator<Item = u32> {
    mapped(include_bytes!("tables/upper.bin"))
}

/// The non-ASCII code points [`casefold`] can map to something else, ascending (as
/// [`lower_mapped`]).
pub fn casefold_mapped() -> impl Iterator<Item = u32> {
    mapped(include_bytes!("tables/casefold.bin"))
}

#[cfg(test)]
mod tests;
