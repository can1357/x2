//! Boolean-only plans for a single range search and a whole-string range repetition.

use objects::{Gc, string::{self, Str}};

use super::syntax::{Mode, Node};

pub(super) struct Predicate {
    lo: u32,
    hi: u32,
    /// `None`: search for one member. Otherwise the whole input must be members.
    repeat: Option<(u32, u32)>,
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

    pub(super) fn test(&self, text: Gc<Str>) -> bool {
        if let Some(bytes) = string::narrow_units(&text) {
            if self.lo > u32::from(u8::MAX) {
                return bytes.is_empty() && self.repeat.is_some_and(|(min, _)| min == 0);
            }
            self.scan(bytes)
        } else if let Some(units) = string::ucs2_units(&text) {
            self.scan(units)
        } else {
            self.scan(string::ucs4_units(&text).expect("a four-byte string"))
        }
    }

    fn scan<T: Copy + Into<u32>>(&self, units: &[T]) -> bool {
        let member = |&unit: &T| {
            let point: u32 = unit.into();
            (self.lo..=self.hi).contains(&point)
        };
        match self.repeat {
            None => units.iter().any(member),
            Some((min, max)) => units.len() >= min as usize
                && (max == u32::MAX || units.len() <= max as usize)
                && units.iter().all(member),
        }
    }
}
