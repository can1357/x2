//! Character sets (sorted disjoint inclusive code-point ranges), 256-bit ASCII/Latin-1
//! bitmasks, case folding helpers, and Unicode character properties.

use core::cmp::Ordering;
use std::sync::LazyLock;

/// Maximum Unicode scalar value (`0x10FFFF`).
pub const MAX_CODEPOINT: u32 = 0x10_FFFF;

/// Canonical case-folding mode for characters and character sets.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum CaseFold {
    /// Exact code-point matching.
    None,
    /// ASCII-only case folding (`A-Z` ↔ `a-z`).
    Ascii,
    /// Unicode simple lowercase folding (CPython SRE `re.IGNORECASE` on `str`).
    PythonUnicode,
    /// ECMAScript legacy UTF-16 `Canonicalize(ch, unicode=false)`.
    JsLegacy,
    /// ECMAScript Unicode `Canonicalize(ch, unicode=true)` (simple case folding).
    JsUnicode,
}

/// A sorted, disjoint, non-adjacent set of inclusive code-point ranges `[lo, hi]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct CharSet {
    ranges: Vec<(u32, u32)>,
}

impl CharSet {
    /// Empty character set.
    #[inline]
    pub const fn new() -> Self {
        Self { ranges: Vec::new() }
    }

    /// Character set containing a single code point.
    #[inline]
    pub fn single(ch: u32) -> Self {
        Self {
            ranges: vec![(ch, ch)],
        }
    }

    /// Character set containing all code points in `[0, max_cp]`.
    #[inline]
    pub fn all(max_cp: u32) -> Self {
        Self {
            ranges: vec![(0, max_cp)],
        }
    }

    /// Builds a normalized [`CharSet`] from arbitrary inclusive `(lo, hi)` ranges.
    pub fn from_ranges(mut ranges: Vec<(u32, u32)>) -> Self {
        ranges.retain(|&(lo, hi)| lo <= hi);
        ranges.sort_unstable();
        ranges.dedup_by(|(lo, hi), (_, prev_hi)| {
            if *lo > prev_hi.saturating_add(1) {
                return false;
            }
            *prev_hi = (*prev_hi).max(*hi);
            true
        });
        Self { ranges }
    }

    /// Builds a [`CharSet`] from an already-sorted, disjoint range slice.
    pub fn from_sorted_ranges(ranges: &[(u32, u32)]) -> Self {
        Self::from_ranges(ranges.to_vec())
    }

    /// The underlying sorted, disjoint, non-adjacent inclusive ranges.
    #[inline]
    pub fn ranges(&self) -> &[(u32, u32)] {
        &self.ranges
    }

    /// Whether no code point belongs to this set.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// Whether `ch` belongs to this set.
    #[inline]
    pub fn contains(&self, ch: u32) -> bool {
        self.ranges
            .binary_search_by(|&(lo, hi)| {
                if hi < ch {
                    Ordering::Less
                } else if lo > ch {
                    Ordering::Greater
                } else {
                    Ordering::Equal
                }
            })
            .is_ok()
    }

    /// If this set contains exactly one code point, returns it.
    #[inline]
    pub const fn single_char(&self) -> Option<u32> {
        match self.ranges.as_slice() {
            [(lo, hi)] if *lo == *hi => Some(*lo),
            _ => None,
        }
    }

    /// If this set is the complement of a single code point over `[0, domain_max]`, returns it.
    pub const fn single_excluded(&self, domain_max: u32) -> Option<u32> {
        match self.ranges.as_slice() {
            [(1, hi)] if *hi == domain_max => Some(0),
            [(0, hi)] if *hi < domain_max && domain_max - *hi == 1 => Some(domain_max),
            [(0, a), (b, hi)] if *hi == domain_max && *b - *a == 2 => Some(*a + 1),
            _ => None,
        }
    }

    /// Returns whether every code point in `[0, domain_max]` is included.
    pub const fn is_full(&self, domain_max: u32) -> bool {
        matches!(self.ranges.as_slice(), [(0, hi)] if *hi >= domain_max)
    }

    /// Adds an inclusive range `[lo, hi]`.
    pub fn add_range(&mut self, lo: u32, hi: u32) {
        if lo > hi {
            return;
        }
        let mut ranges = core::mem::take(&mut self.ranges);
        ranges.push((lo, hi));
        *self = Self::from_ranges(ranges);
    }

    /// Union of two character sets.
    pub fn union(&self, other: &Self) -> Self {
        let mut ranges = Vec::with_capacity(self.ranges.len() + other.ranges.len());
        ranges.extend_from_slice(&self.ranges);
        ranges.extend_from_slice(&other.ranges);
        Self::from_ranges(ranges)
    }

    /// Intersection of two character sets.
    pub fn intersect(&self, other: &Self) -> Self {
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

    /// Complement of this set within `[0, max_cp]`.
    pub fn complement(&self, max_cp: u32) -> Self {
        let mut out = Vec::with_capacity(self.ranges.len() + 1);
        let mut next = 0u32;
        for &(lo, hi) in &self.ranges {
            if lo > max_cp {
                break;
            }
            if lo > next {
                out.push((next, lo - 1));
            }
            if hi >= max_cp {
                return Self { ranges: out };
            }
            next = hi + 1;
        }
        if next <= max_cp {
            out.push((next, max_cp));
        }
        Self { ranges: out }
    }

    /// Restricts this set to `[0, max_cp]`.
    pub fn clip(&self, max_cp: u32) -> Self {
        let mut out = Vec::new();
        for &(lo, hi) in &self.ranges {
            if lo > max_cp {
                break;
            }
            out.push((lo, hi.min(max_cp)));
        }
        Self { ranges: out }
    }

    /// Extracts a 256-bit mask for code points `0..=255`.
    pub fn byte_mask(&self) -> [u64; 4] {
        let mut mask = [0u64; 4];
        for &(lo, hi) in &self.ranges {
            if lo > 255 {
                break;
            }
            let end = hi.min(255);
            for b in lo..=end {
                mask[(b >> 6) as usize] |= 1u64 << (b & 63);
            }
        }
        mask
    }

    /// Returns a 256-bit mask for `0..=255` ONLY if this set contains no code points above 255.
    pub fn narrow_only_mask(&self) -> Option<[u64; 4]> {
        if self.ranges.last().is_some_and(|&(_, hi)| hi > 255) {
            return None;
        }
        Some(self.byte_mask())
    }

    /// Expands this set under ASCII case folding (`a-z` ↔ `A-Z`).
    pub fn expand_ascii_case(&self) -> Self {
        let mut ranges = self.ranges.clone();
        for b in b'A'..=b'Z' {
            let up = u32::from(b);
            let lo = u32::from(b + 32);
            if self.contains(up) {
                ranges.push((lo, lo));
            }
            if self.contains(lo) {
                ranges.push((up, up));
            }
        }
        Self::from_ranges(ranges)
    }

    /// Returns whether this set has any non-ASCII (`>= 128`) members.
    pub fn has_non_ascii(&self) -> bool {
        self.ranges.last().is_some_and(|&(_, hi)| hi >= 128)
    }

    /// Returns whether this set has any non-Latin1 (`>= 256`) members.
    pub fn has_non_latin1(&self) -> bool {
        self.ranges.last().is_some_and(|&(_, hi)| hi >= 256)
    }

    /// Returns `true` if the set fits within `max_ranges` inclusive intervals on `[0, domain_max]`.
    pub fn range_count_within(&self, domain_max: u32) -> usize {
        self.ranges
            .iter()
            .filter(|&&(lo, _)| lo <= domain_max)
            .count()
    }

    /// Returns the distinct ranges within `[0, domain_max]`.
    pub fn clipped_ranges(&self, domain_max: u32) -> Vec<(u32, u32)> {
        self.clip(domain_max).ranges
    }

    /// Returns a 256-byte lookup table (`0` or `1`) for code units `0..=255`.
    pub fn byte_table(&self) -> [u8; 256] {
        let mut table = [0u8; 256];
        for &(lo, hi) in &self.ranges {
            if lo > 255 {
                break;
            }
            for b in lo..=hi.min(255) {
                table[b as usize] = 1;
            }
        }
        table
    }
}

/// ASCII lowercase fold (`A-Z` → `a-z`).
#[inline]
pub const fn ascii_lower(ch: u32) -> u32 {
    if ch >= b'A' as u32 && ch <= b'Z' as u32 {
        ch + 32
    } else {
        ch
    }
}

/// CPython SRE simple lowercase mapping.
#[inline]
pub fn python_lower(ch: u32) -> u32 {
    if ch < 128 {
        return ascii_lower(ch);
    }
    if ch > MAX_CODEPOINT {
        return ch;
    }
    unicode::lower(ch).as_slice().first().copied().unwrap_or(ch)
}

/// CPython SRE simple uppercase mapping.
#[inline]
pub fn python_upper(ch: u32) -> u32 {
    if ch < 128 {
        return if ch >= b'a' as u32 && ch <= b'z' as u32 {
            ch - 32
        } else {
            ch
        };
    }
    if ch > MAX_CODEPOINT {
        return ch;
    }
    unicode::upper(ch).as_slice().first().copied().unwrap_or(ch)
}

/// ECMAScript Unicode simple case fold (`scf(c)`).
#[inline]
pub fn js_simple_fold(ch: u32) -> u32 {
    if ch < 0x80 {
        return ascii_lower(ch);
    }
    if ch > MAX_CODEPOINT || (0xD800..0xE000).contains(&ch) {
        return ch;
    }
    let full = unicode::casefold(ch);
    if let [one] = full.as_slice() {
        return *one;
    }
    if let [lower] = unicode::lower(ch).as_slice()
        && *lower != ch
        && unicode::casefold(*lower).as_slice() == full.as_slice()
    {
        return *lower;
    }
    ch
}

/// ECMAScript `Canonicalize(rer, ch)`.
#[inline]
pub fn js_canonicalize(ch: u32, unicode_mode: bool) -> u32 {
    if unicode_mode {
        return js_simple_fold(ch);
    }
    if ch < 0x80 {
        return if (0x61..=0x7A).contains(&ch) {
            ch - 32
        } else {
            ch
        };
    }
    if ch > 0xFFFF || (0xD800..0xE000).contains(&ch) {
        return ch;
    }
    match unicode::upper(ch).as_slice() {
        [upper] if (0x80..=0xFFFF).contains(upper) => *upper,
        _ => ch,
    }
}

/// Applies `fold` to a single code point.
#[inline]
pub fn fold_char(ch: u32, fold: CaseFold) -> u32 {
    match fold {
        CaseFold::None => ch,
        CaseFold::Ascii => ascii_lower(ch),
        CaseFold::PythonUnicode => python_lower(ch),
        CaseFold::JsLegacy => js_canonicalize(ch, false),
        CaseFold::JsUnicode => js_canonicalize(ch, true),
    }
}

/// Standard ASCII `\d`.
pub fn ascii_digits() -> CharSet {
    CharSet::from_ranges(vec![(u32::from(b'0'), u32::from(b'9'))])
}

/// Standard ASCII `\w`.
pub fn ascii_word_set() -> CharSet {
    CharSet::from_ranges(vec![
        (u32::from(b'0'), u32::from(b'9')),
        (u32::from(b'A'), u32::from(b'Z')),
        (u32::from(b'_'), u32::from(b'_')),
        (u32::from(b'a'), u32::from(b'z')),
    ])
}

/// Standard ASCII `\s` (`\t\n\x0b\x0c\r `).
pub fn ascii_space_set() -> CharSet {
    CharSet::from_ranges(vec![(9, 13), (32, 32)])
}

/// ASCII word character check (`[0-9A-Za-z_]`).
#[inline]
pub const fn is_ascii_word(ch: u32) -> bool {
    ch == 95 || (ch < 128 && (ch as u8).is_ascii_alphanumeric())
}

/// Unicode word character check (`_` or `unicode::isalnum`).
#[inline]
pub fn is_unicode_word(ch: u32) -> bool {
    ch == 95 || unicode::isalnum(ch)
}

/// JS extended word character check (`[0-9A-Za-z_]` plus U+017F and U+212A).
#[inline]
pub const fn is_js_word(ch: u32, extended: bool) -> bool {
    is_ascii_word(ch) || (extended && (ch == 0x17F || ch == 0x212A))
}

/// JS `LineTerminator` check (`\n`, `\r`, U+2028, U+2029).
#[inline]
pub const fn is_js_line_terminator(ch: u32) -> bool {
    matches!(ch, 0x0A | 0x0D | 0x2028 | 0x2029)
}

/// Standard JS `\s`.
pub fn js_space_set() -> CharSet {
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

/// Python's Unicode `\\d`: the decimal digits (`str.isdecimal`, CPython's
/// `Py_UNICODE_ISDECIMAL`), from the generated table of `classes.rs`.
pub fn unicode_digit_set() -> CharSet {
    CharSet::from_ranges(crate::classes::DIGIT.to_vec())
}

/// Python's Unicode `\\s`: whitespace (`str.isspace`, `Py_UNICODE_ISSPACE`).
pub fn unicode_space_set() -> CharSet {
    CharSet::from_ranges(crate::classes::SPACE.to_vec())
}

/// Python's Unicode `\\w`: `_` and the alphanumerics ([`is_unicode_word`]).
pub fn unicode_word_set() -> CharSet {
    CharSet::from_ranges(crate::classes::WORD.to_vec())
}

/// `_sre`'s Unicode line breaks: where `str.splitlines` splits (`Py_UNICODE_ISLINEBREAK`).
pub fn unicode_linebreak_set() -> CharSet {
    CharSet::from_ranges(crate::classes::LINEBREAK.to_vec())
}

/// The code points whose Unicode property record satisfies `test`, such as
/// [`unicode::isdecimal`], [`unicode::isalnum`] or a [`unicode::category`] test.
///
/// Built from the runs of [`unicode::record_runs`], testing one code point per run, so `test`
/// must depend only on a code point's property record (category, bidi class, the `str`
/// predicates and case flags), not on its case mappings or value.
pub fn record_property_set(test: impl Fn(u32) -> bool) -> CharSet {
    let [set] = record_property_sets([&test]);
    set
}

/// [`record_property_set`] for several tests in one pass over the property records.
pub fn record_property_sets<const N: usize>(tests: [&dyn Fn(u32) -> bool; N]) -> [CharSet; N] {
    let mut sets: [CharSet; N] = core::array::from_fn(|_| CharSet::new());
    unicode::record_runs(|first, last| {
        for (test, set) in tests.iter().zip(&mut sets) {
            if test(first) {
                match set.ranges.last_mut() {
                    Some(previous) if previous.1 + 1 == first => previous.1 = last,
                    _ => set.ranges.push((first, last)),
                }
            }
        }
    });
    sets
}

/// Expands a [`CharSet`] so every code point `c` in `0..=0x10FFFF` whose folded form matches
/// any member of `self` is included (closed under case equivalence).
pub fn close_case_fold(set: &CharSet, fold: CaseFold) -> CharSet {
    let mut targets = set.ranges.clone();
    for &(cp, folded) in case_changes(fold) {
        if set.contains(cp) {
            targets.push((folded, folded));
        }
    }
    preimage(&CharSet::from_ranges(targets), fold)
}

/// Characters accepted by `set.contains(fold_char(c, fold))`. Unlike closing a source
/// character class under equivalence, this does not fold the set's own members.
pub(crate) fn preimage(set: &CharSet, fold: CaseFold) -> CharSet {
    let mut ranges = Vec::new();
    let mut changes = case_changes(fold).iter().copied().peekable();
    for &(lo, hi) in set.ranges() {
        while let Some((cp, target)) = changes.next_if(|&(cp, _)| cp < lo) {
            if set.contains(target) {
                ranges.push((cp, cp));
            }
        }
        let mut start = lo;
        while let Some((cp, target)) = changes.next_if(|&(cp, _)| cp <= hi) {
            if !set.contains(target) {
                if start < cp {
                    ranges.push((start, cp - 1));
                }
                start = cp + 1;
            }
        }
        if start <= hi {
            ranges.push((start, hi));
        }
    }
    ranges.extend(
        changes
            .filter(|&(_, target)| set.contains(target))
            .map(|(cp, _)| (cp, cp)),
    );
    CharSet::from_ranges(ranges)
}

/// The code points `fold` changes, ascending, each with its folded form.
///
/// Only ASCII and the code points with an entry in the case table `fold` reads can change,
/// so the tables are built from those (a few thousand) rather than from every code point.
fn case_changes(fold: CaseFold) -> &'static [(u32, u32)] {
    type Changes = Vec<(u32, u32)>;
    fn build(fold: CaseFold, mapped: impl Iterator<Item = u32>) -> Changes {
        (0..128)
            .chain(mapped)
            .filter_map(|cp| {
                let target = fold_char(cp, fold);
                (target != cp).then_some((cp, target))
            })
            .collect()
    }
    static ASCII: LazyLock<Changes> = LazyLock::new(|| build(CaseFold::Ascii, core::iter::empty()));
    static PYTHON: LazyLock<Changes> =
        LazyLock::new(|| build(CaseFold::PythonUnicode, unicode::lower_mapped()));
    static LEGACY: LazyLock<Changes> =
        LazyLock::new(|| build(CaseFold::JsLegacy, unicode::upper_mapped()));
    static UNICODE: LazyLock<Changes> =
        LazyLock::new(|| build(CaseFold::JsUnicode, unicode::casefold_mapped()));
    match fold {
        CaseFold::None => &[],
        CaseFold::Ascii => &ASCII,
        CaseFold::PythonUnicode => &PYTHON,
        CaseFold::JsLegacy => &LEGACY,
        CaseFold::JsUnicode => &UNICODE,
    }
}

/// [`fold_char`] of every code point below 256 under `fold`, built once per fold: byte-level
/// analysis ([`crate::hir::Atom::byte_mask`]) asks for all of them, for every folded atom.
pub fn latin1_folds(fold: CaseFold) -> &'static [u32; 256] {
    type Folds = [u32; 256];
    fn build(fold: CaseFold) -> Folds {
        core::array::from_fn(|cp| fold_char(cp as u32, fold))
    }
    static NONE: Folds = {
        let mut folds = [0; 256];
        let mut cp = 0;
        while cp < 256 {
            folds[cp] = cp as u32;
            cp += 1;
        }
        folds
    };
    static ASCII: LazyLock<Folds> = LazyLock::new(|| build(CaseFold::Ascii));
    static PYTHON: LazyLock<Folds> = LazyLock::new(|| build(CaseFold::PythonUnicode));
    static LEGACY: LazyLock<Folds> = LazyLock::new(|| build(CaseFold::JsLegacy));
    static UNICODE: LazyLock<Folds> = LazyLock::new(|| build(CaseFold::JsUnicode));
    match fold {
        CaseFold::None => &NONE,
        CaseFold::Ascii => &ASCII,
        CaseFold::PythonUnicode => &PYTHON,
        CaseFold::JsLegacy => &LEGACY,
        CaseFold::JsUnicode => &UNICODE,
    }
}

#[cfg(test)]
mod class_tables {
    use super::{CharSet, is_unicode_word, record_property_sets};

    /// The generated tables of Python's classes are the `unicode` crate's predicates, which
    /// the interpreters test one code point at a time: every tier agrees on every code point.
    #[test]
    fn class_tables_match_the_unicode_predicates() {
        let computed = record_property_sets([
            &unicode::isdecimal,
            &unicode::isspace,
            &is_unicode_word,
            &unicode::is_linebreak,
        ]);
        let tables: [CharSet; 4] = [
            super::unicode_digit_set(),
            super::unicode_space_set(),
            super::unicode_word_set(),
            super::unicode_linebreak_set(),
        ];
        for (set, table) in computed.iter().zip(&tables) {
            assert_eq!(set.ranges(), table.ranges());
        }
    }
}
