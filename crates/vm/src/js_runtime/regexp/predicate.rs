//! Boolean-only plans for a single range search and a whole-string range repetition.

use objects::{Gc, string::{self, Str}};

use super::syntax::{Mode, Node};

/// A capture-free single BMP range, excluding all surrogate units. A trace can
/// embed these scalar operands after guarding the immutable compiled payload.
#[derive(Clone, Copy)]
pub struct Predicate {
    /// Inclusive lower bound.
    pub lo: u32,
    /// Inclusive upper bound.
    pub hi: u32,
    /// `None`: search for one member. Otherwise the whole input must be members.
    pub repeat: Option<(u32, u32)>,
}

impl Predicate {
    pub(super) fn compile(node: &Node, mode: Mode) -> Option<Self> {
        if mode.ignore_case { return None; }
        let (atom, repeat) = match node {
            Node::Seq(nodes) if !mode.multiline => match nodes.as_slice() {
                [Node::LineStart, Node::Repeat { node, min, max, .. }, Node::LineEnd] =>
                    (node.as_ref(), Some((*min, *max))),
                _ => return None,
            },
            // An unanchored `atom+` or `atom{1,N}` matches somewhere iff `atom` does.
            Node::Repeat { node, min: 1, max: 1.., .. } => (node.as_ref(), None),
            atom => (atom, None),
        };
        let (lo, hi) = match atom {
            Node::Char(c) => (*c, *c),
            Node::Class { set, invert: false } => {
                let &[range] = set.ranges() else { return None };
                range
            }
            _ => return None,
        };
        // These members denote exactly the same individual unit in every JS mode and
        // every VM string width. No surrogate pair (stored together or separately)
        // can contribute a member, even when the expression is in code-unit mode.
        if hi > 0xffff || (lo <= 0xdfff && hi >= 0xd800) { return None; }
        Some(Self { lo, hi, repeat })
    }

    /// Boolean result without allocating or consulting `RegExp` or its prototypes.
    #[inline]
    pub fn test(self, text: Gc<Str>) -> bool {
        let len = string::len(text);
        if let Some((min, max)) = self.repeat
            && (len < min as usize || (max != u32::MAX && len > max as usize))
        {
            return false;
        }
        let all = self.repeat.is_some();
        if len == 0 { return all; }
        // Only upper bounds are proofs: C extensions can construct an over-wide
        // string, so a wider representation does not prove a wide character exists.
        let upper = if string::is_ascii(text) { 127 } else {
            match string::unit_width(text) { 1 => 255, 2 => 65535, _ => 0x10ffff }
        };
        if self.lo > upper { return false; }
        if self.lo == 0 && self.hi >= upper { return true; }
        if let Some(bytes) = string::narrow_units(&text) {
            // The bounds now fit the representation; clipping the upper bound keeps
            // the scan in byte lanes instead of widening a Latin-1 block to u32s.
            scan(bytes, self.lo as u8, self.hi.min(255) as u8, all)
        } else if let Some(units) = string::ucs2_units(&text) {
            scan(units, self.lo as u16, self.hi as u16, all)
        } else {
            scan(string::ucs4_units(&text).expect("a four-byte string"), self.lo, self.hi, all)
        }
    }
}

/// Find the first member (search) or nonmember (whole-string test). Keep a cheap
/// first-unit exit, then reduce fixed-size blocks without a branch for every unit.
#[inline]
fn scan<T: Copy + Ord>(units: &[T], lo: T, hi: T, all: bool) -> bool {
    let decisive = |unit: T| ((unit >= lo) & (unit <= hi)) != all;
    if decisive(units[0]) { return !all; }
    let (blocks, tail) = units[1..].as_chunks::<16>();
    for block in blocks {
        if block.iter().fold(false, |found, &unit| found | decisive(unit)) {
            return !all;
        }
    }
    if tail.iter().any(|&unit| decisive(unit)) { !all } else { all }
}
