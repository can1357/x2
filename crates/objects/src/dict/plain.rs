//! Shared layouts of the *string entries* of certified materialized dictionaries.
//! A symbol or a hole occupies an anonymous position. Such layouts fix named
//! string slots and absences; they never fix symbol identities or dictionary size.

use std::collections::HashMap;

use abi::Value;

use super::Dict;
use crate::{Gc, string::{self, Str}};

struct Layout {
    id: u8,
    keys: Box<[Value]>,
}

/// Ids are never recycled: a live table can keep its hint for its entire lifetime.
/// Only repeated layouts are admitted. Unique JSON objects must not retain an
/// unbounded number of names or consume the entire id space at startup.
#[derive(Default)]
pub(super) struct Layouts {
    layouts: HashMap<u64, Layout>,
    candidates: [u64; 32],
    retained_units: usize,
}

impl Layouts {
    pub(super) fn report(&self, roots: &mut gc::Roots<'_>) {
        for layout in self.layouts.values() {
            roots.values(&layout.keys);
        }
    }

    /// Each key is an exact str or MISSING, at the receiver's physical entry index.
    /// Hash collisions never alias: equality checks the complete ordered witness.
    pub(super) fn intern(&mut self, fingerprint: u64, keys: &[Value]) -> u8 {
        if let Some(layout) = self.layouts.get(&fingerprint) {
            return if keys.len() == layout.keys.len() && keys.iter().zip(&layout.keys).all(|(&a, &b)| {
                a == b || Gc::<Str>::exact(a).zip(Gc::<Str>::exact(b)).is_some_and(|(x, y)| string::eq(x, y))
            }) { layout.id } else { 0 };
        }
        if self.layouts.len() == usize::from(u8::MAX) { return 0; }
        let candidate = &mut self.candidates[(fingerprint as usize) & 31];
        if *candidate != fingerprint {
            *candidate = fingerprint;
            return 0;
        }
        // Limit the amount of string data kept alive as well as the number of
        // witnesses. Bound bytes conservatively (e.g. a four-byte-wide string).
        let units = keys.iter().filter_map(|&k| Gc::<Str>::exact(k))
            .try_fold(self.retained_units, |n, key| n.checked_add(string::len(key)));
        let Some(total) = units.filter(|&n| n <= 1 << 16) else { return 0; };
        let mut copy = Vec::new();
        if copy.try_reserve_exact(keys.len()).is_err() || self.layouts.try_reserve(1).is_err() { return 0; }
        copy.extend_from_slice(keys);
        let id = (self.layouts.len() + 1) as u8;
        self.layouts.insert(fingerprint, Layout { id, keys: copy.into_boxed_slice() });
        self.retained_units = total;
        id
    }
}

/// The marker is the lifetime guard for the borrowed watcher byte. Every
/// structural, watcher, or JS descriptor mutation retires the marker first.
#[inline(always)]
pub fn layout(dict: Gc<Dict>) -> u8 {
    if dict.shape.plain_table() { dict.watchers.get() } else { 0 }
}
