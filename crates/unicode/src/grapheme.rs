//! Blocks, grapheme-cluster properties, XID membership and extended grapheme clusters.
//!
//! These are `CPython` 3.15's additions to `unicodedata`. Per-code-point values
//! live in one two-stage trie of little-endian u16 values: bits 0-3 are the
//! [`GraphemeClusterBreak`] index, bits 4-5 the [`IndicConjunctBreak`] index,
//! bit 6 `Extended_Pictographic`, bit 7 `XID_Start` and bit 8 `XID_Continue`.
//! Blocks are sorted disjoint ranges found by binary search. Segmentation
//! follows the extended grapheme cluster rules of UAX #29 (GB3-GB999,
//! including `GB9c` conjunct clusters), with no context outside the segmented
//! range, exactly like `unicodedata.iter_graphemes`.

use crate::{tables, trie};

static GRAPHEME_INDEX: &[u8] = include_bytes!("tables/grapheme_index.bin");
static GRAPHEME_BLOCKS: &[u8] = include_bytes!("tables/grapheme_blocks.bin");

/// A `Grapheme_Cluster_Break` value, in the generator's canonical order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum GraphemeClusterBreak {
    /// `Other`: no special behaviour.
    Other,
    /// `CR`: carriage return.
    Cr,
    /// `LF`: line feed.
    Lf,
    /// `Control`: controls and separators that always break.
    Control,
    /// `Extend`: extending marks.
    Extend,
    /// `ZWJ`: zero width joiner.
    Zwj,
    /// `Regional_Indicator`: flag halves.
    RegionalIndicator,
    /// `Prepend`: prepended concatenation marks.
    Prepend,
    /// `SpacingMark`: spacing combining marks.
    SpacingMark,
    /// `L`: Hangul leading jamo.
    L,
    /// `V`: Hangul vowel jamo.
    V,
    /// `T`: Hangul trailing jamo.
    T,
    /// `LV`: Hangul LV syllable.
    Lv,
    /// `LVT`: Hangul LVT syllable.
    Lvt,
}

const GRAPHEME_BREAKS: [GraphemeClusterBreak; 14] = [
    GraphemeClusterBreak::Other,
    GraphemeClusterBreak::Cr,
    GraphemeClusterBreak::Lf,
    GraphemeClusterBreak::Control,
    GraphemeClusterBreak::Extend,
    GraphemeClusterBreak::Zwj,
    GraphemeClusterBreak::RegionalIndicator,
    GraphemeClusterBreak::Prepend,
    GraphemeClusterBreak::SpacingMark,
    GraphemeClusterBreak::L,
    GraphemeClusterBreak::V,
    GraphemeClusterBreak::T,
    GraphemeClusterBreak::Lv,
    GraphemeClusterBreak::Lvt,
];

const GRAPHEME_BREAK_NAMES: [&str; 14] = [
    "Other",
    "CR",
    "LF",
    "Control",
    "Extend",
    "ZWJ",
    "Regional_Indicator",
    "Prepend",
    "SpacingMark",
    "L",
    "V",
    "T",
    "LV",
    "LVT",
];

impl GraphemeClusterBreak {
    /// Return the property value name `unicodedata.grapheme_cluster_break` returns.
    pub const fn as_str(self) -> &'static str {
        GRAPHEME_BREAK_NAMES[self as usize]
    }
}

/// An `Indic_Conjunct_Break` value, in the generator's canonical order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum IndicConjunctBreak {
    /// `None`: not part of a conjunct cluster.
    None,
    /// `Linker`: a virama joining consonants.
    Linker,
    /// `Consonant`: a conjunct-forming consonant.
    Consonant,
    /// `Extend`: an extender inside a conjunct cluster.
    Extend,
}

const CONJUNCT_BREAKS: [IndicConjunctBreak; 4] = [
    IndicConjunctBreak::None,
    IndicConjunctBreak::Linker,
    IndicConjunctBreak::Consonant,
    IndicConjunctBreak::Extend,
];

const CONJUNCT_BREAK_NAMES: [&str; 4] = ["None", "Linker", "Consonant", "Extend"];

impl IndicConjunctBreak {
    /// Return the property value name `unicodedata.indic_conjunct_break` returns.
    pub const fn as_str(self) -> &'static str {
        CONJUNCT_BREAK_NAMES[self as usize]
    }
}

fn bits(cp: u32) -> usize {
    trie(cp, GRAPHEME_INDEX, GRAPHEME_BLOCKS)
}

/// Return `unicodedata.block(chr(cp))`, `"No_Block"` outside every block.
pub fn block(cp: u32) -> &'static str {
    assert!(cp <= 0x10_FFFF, "code point out of range");
    let index = tables::BLOCKS.partition_point(|&(_, high, _)| high < cp);
    match tables::BLOCKS.get(index) {
        Some(&(low, _, name)) if low <= cp => name,
        _ => "No_Block",
    }
}

/// Return the `Grapheme_Cluster_Break` property.
pub fn grapheme_cluster_break(cp: u32) -> GraphemeClusterBreak {
    GRAPHEME_BREAKS[bits(cp) & 15]
}

/// Return the `Indic_Conjunct_Break` property.
pub fn indic_conjunct_break(cp: u32) -> IndicConjunctBreak {
    CONJUNCT_BREAKS[(bits(cp) >> 4) & 3]
}

/// Return the `Extended_Pictographic` property.
pub fn extended_pictographic(cp: u32) -> bool {
    bits(cp) & (1 << 6) != 0
}

/// Return the `XID_Start` property (`unicodedata.isxidstart`).
pub fn is_xid_start(cp: u32) -> bool {
    bits(cp) & (1 << 7) != 0
}

/// Return the `XID_Continue` property (`unicodedata.isxidcontinue`).
pub fn is_xid_continue(cp: u32) -> bool {
    bits(cp) & (1 << 8) != 0
}

/// Return the end of the extended grapheme cluster that starts at `start`.
///
/// `at(i)` yields the code point at index `i` for `i < end`; the result is in
/// `start + 1..=end`. Requires `start < end`. Nothing before `start` or at or
/// after `end` is consulted.
pub fn next_boundary(at: impl Fn(usize) -> u32, start: usize, end: usize) -> usize {
    use GraphemeClusterBreak as B;
    assert!(start < end, "empty grapheme range");
    let first = bits(at(start));
    let mut previous = GRAPHEME_BREAKS[first & 15];
    // Consecutive regional indicators ending at `previous` (GB12/GB13).
    let mut regional = usize::from(previous == B::RegionalIndicator);
    // GB11: 1 after ExtPict Extend*, 2 after ExtPict Extend* ZWJ.
    let mut pictographic = u8::from(first & (1 << 6) != 0);
    // GB9c: 1 after Consonant [Extend Linker]* without a Linker, 2 with one.
    let mut conjunct = u8::from(CONJUNCT_BREAKS[(first >> 4) & 3] == IndicConjunctBreak::Consonant);
    let mut index = start + 1;
    while index < end {
        let value = bits(at(index));
        let current = GRAPHEME_BREAKS[value & 15];
        let incb = CONJUNCT_BREAKS[(value >> 4) & 3];
        let is_pictographic = value & (1 << 6) != 0;
        let joins = match (previous, current) {
            (B::Cr, B::Lf) => true,
            (B::Control | B::Cr | B::Lf, _) | (_, B::Control | B::Cr | B::Lf) => false,
            (B::L, B::L | B::V | B::Lv | B::Lvt)
            | (B::Lv | B::V, B::V | B::T)
            | (B::Lvt | B::T, B::T)
            | (_, B::Extend | B::Zwj | B::SpacingMark)
            | (B::Prepend, _) => true,
            (B::RegionalIndicator, B::RegionalIndicator) => regional % 2 == 1,
            _ => {
                (incb == IndicConjunctBreak::Consonant && conjunct == 2)
                    || (is_pictographic && pictographic == 2)
            }
        };
        if !joins {
            break;
        }
        regional = if current == B::RegionalIndicator {
            regional + 1
        } else {
            0
        };
        pictographic = match (pictographic, current) {
            _ if is_pictographic => 1,
            (1, B::Extend) => 1,
            (1, B::Zwj) => 2,
            _ => 0,
        };
        conjunct = match (conjunct, incb) {
            (_, IndicConjunctBreak::Consonant) => 1,
            (1 | 2, IndicConjunctBreak::Extend) => conjunct,
            (1 | 2, IndicConjunctBreak::Linker) => 2,
            _ => 0,
        };
        previous = current;
        index += 1;
    }
    index
}
