//! `CPython` 3.14.6 Unicode properties, including surrogate code points.
//!
//! The database is Unicode 16.0.0, not the host Rust Unicode database. Every
//! code-point argument must be in `0..=0x10_FFFF`; out-of-range inputs panic.
//! Full case mappings are context-free: callers implement final sigma in
//! `str.lower` with [`is_cased`] and [`is_case_ignorable`].
//!
//! Regenerate deterministically with the reference interpreter:
//! `python3.14 crates/unicode/generate.py` (requires `CPython` 3.14.6).
//! An optional `--ucd /path/to/UCD.zip` avoids downloading the hash-pinned UCD.
//! Properties use shared 256-code-point blocks and fixed-width records; names
//! use lexical front coding in blocks of 16, plus a code-point trie. Hangul
//! and hexadecimal derived names are computed, including `CPython`'s unusual
//! reverse-only Tangut names. All lookups and returned names avoid allocation.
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
//! Binary table sizes: shared properties (including ASCII) 374,276 bytes;
//! numeric fractions 2,320; decompositions 227,713; lower/upper/title/fold maps
//! 24,820/26,384/25,143/26,469; compressed names and indices 553,224.
//! Generated Rust metadata (including reference checksums and sequence names)
//! occupies 37,726 source bytes; total generated files occupy 1,298,075 bytes.

use std::str;

mod names;
mod tables;

pub use names::{Name, lookup, name, named_sequence};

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

fn record(cp: u32) -> &'static [u8] {
    if cp < 128 {
        let offset = cp as usize * 14;
        return &include_bytes!("tables/ascii.bin")[offset..offset + 14];
    }
    let id = trie(
        cp,
        include_bytes!("tables/properties_index.bin"),
        include_bytes!("tables/properties_blocks.bin"),
    );
    &include_bytes!("tables/records.bin")[id * 14..id * 14 + 14]
}

fn flag(cp: u32, bit: u32) -> bool {
    u16_at(record(cp), 4) & (1 << bit) != 0
}

/// Return `unicodedata.category(chr(cp))`.
pub fn category(cp: u32) -> Category {
    CATEGORIES[usize::from(record(cp)[0])]
}

/// Return the bidirectional class, or the empty string for undefined classes.
pub fn bidirectional(cp: u32) -> &'static str {
    BIDI[usize::from(record(cp)[1])]
}

/// Return the East Asian width abbreviation, including unassigned characters.
pub fn east_asian_width(cp: u32) -> &'static str {
    WIDTH[usize::from(record(cp)[2])]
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
    let offset = u32_at(record(cp), 10) as usize;
    let tail = &include_bytes!("tables/decomposition.bin")[offset..];
    let end = tail
        .iter()
        .position(|&byte| byte == 0)
        .expect("generated terminator");
    str::from_utf8(&tail[..end]).expect("generated ASCII decomposition")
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
    let value = record(cp)[6];
    (value != 255).then_some(value)
}

/// Return the optional digit value, including non-decimal digits.
pub fn digit(cp: u32) -> Option<u8> {
    let value = record(cp)[7];
    (value != 255).then_some(value)
}

/// Return the optional exact numeric value.
pub fn numeric(cp: u32) -> Option<Rational> {
    let id = usize::from(u16_at(record(cp), 8));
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

#[cfg(test)]
mod tests;
