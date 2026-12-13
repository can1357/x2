//! Shared layouts of the *string entries* of certified materialized dictionaries.
//! A symbol or a hole occupies an anonymous position. Such layouts fix named
//! string slots and absences; they never fix symbol identities or dictionary size.

use core::cell::Cell;

use fast_hash::FastMap;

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
    by_fingerprint: FastMap<u64, Layout>,
    candidates: [u64; 32],
    retained_units: usize,
    // Compiled code can keep a pointer into a boxed projection for this runtime's
    // lifetime. The key is a string hash; a collision simply declines the hint.
    projections: FastMap<i64, Projection>,
}

struct Projection {
    name: Gc<Str>,
    filled: usize,
    indices: Box<[Cell<u8>; 256]>,
}

impl Layouts {
    /// Whether no layout was registered and no projection made (a heap image, ADR 0213,
    /// carries none: their keys are fingerprints and hashes of this runtime).
    pub(super) fn is_empty(&self) -> bool {
        self.by_fingerprint.is_empty() && self.projections.is_empty()
    }

    pub(super) fn report(&self, roots: &mut gc::Roots<'_>) {
        for layout in self.by_fingerprint.values() {
            roots.values(&layout.keys);
        }
        for projection in self.projections.values() {
            roots.object(projection.name.as_ptr());
        }
    }

    /// Each key is an exact str or MISSING, at the receiver's physical entry index.
    /// Hash collisions never alias: equality checks the complete ordered witness.
    pub(super) fn intern(&mut self, fingerprint: u64, keys: &[Value]) -> u8 {
        if let Some(layout) = self.by_fingerprint.get(&fingerprint) {
            return if keys.len() == layout.keys.len() && keys.iter().zip(&layout.keys).all(|(&a, &b)| {
                a == b || Gc::<Str>::exact(a).zip(Gc::<Str>::exact(b)).is_some_and(|(x, y)| string::eq(x, y))
            }) { layout.id } else { 0 };
        }
        if self.by_fingerprint.len() == usize::from(u8::MAX) { return 0; }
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
        if copy.try_reserve_exact(keys.len()).is_err() || self.by_fingerprint.try_reserve(1).is_err() { return 0; }
        copy.extend_from_slice(keys);
        let id = (self.by_fingerprint.len() + 1) as u8;
        self.by_fingerprint.insert(fingerprint, Layout { id, keys: copy.into_boxed_slice() });
        self.retained_units = total;
        id
    }
}

/// A registered layout that does not contain the requested string.
pub const NAMED_ABSENT: u8 = 254;

/// Runtime-owned table of physical string ordinals indexed by `plain_layout`.
///
/// 255 means an unregistered layout, 254 a known absence; the remaining bytes
/// are entry indices. Each byte is immutable once its layout is registered.
/// The pointer is valid until runtime teardown. Reads must guard the
/// plain-table marker first.
pub fn named_indices(rt: &crate::Rt, name: Gc<Str>) -> Option<*const u8> {
    let mut state = rt.shared.get().literal_shapes.plain.borrow_mut();
    let Layouts { by_fingerprint: layouts, projections, .. } = &mut *state;
    let hash = string::hash(rt, name);
    if !projections.contains_key(&hash) {
        // Bound both the table storage and the names we keep rooted. Missing
        // predictions only prevent an optimization.
        if projections.len() == 128 || string::len(name) > 128 { return None; }
        projections.try_reserve(1).ok()?;
    }
    let p = projections.entry(hash).or_insert_with(|| Projection {
        name, filled: 0, indices: Box::new([const { Cell::new(u8::MAX) }; 256]),
    });
    if p.name != name && !string::eq(p.name, name) { return None; }
    if p.filled < layouts.len() {
        for layout in layouts.values().filter(|l| usize::from(l.id) > p.filled) {
            // Plain certificates are bounded to 128 physical positions.
            let index = layout.keys.iter().position(|&k| Gc::<Str>::exact(k)
                .is_some_and(|k| k == name || string::eq(k, name)));
            p.indices[usize::from(layout.id)].set(index.map_or(NAMED_ABSENT, |i| i as u8));
        }
        p.filled = layouts.len();
    }
    Some(p.indices.as_ptr().cast())
}

/// The marker is the lifetime guard for the borrowed watcher byte. Every
/// structural, watcher, or JS descriptor mutation retires the marker first.
#[inline(always)]
pub fn layout(dict: Gc<Dict>) -> u8 {
    if dict.shape.plain_table() { dict.watchers.get() } else { 0 }
}
