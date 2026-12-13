//! The direct subclasses of every type, for `type.__subclasses__()` and version
//! invalidation.
//!
//! The table holds its classes weakly, as CPython's `tp_subclasses` (a dict of weak
//! references) does: a class dies when the program drops it, however long its bases live.
//! It lives in the runtime, outside the heap, and the collector's weak sweep clears the
//! entries of dead subclasses and drops the rows of dead bases ([`Subclasses::sweep`]).
//!
//! Cleared entries keep positions stable while a caller walks a row by index across code
//! that may collect; a row is compacted only when a subclass is added to it and the row is
//! full.

use core::mem;
use core::ptr::NonNull;
use std::collections::HashMap;

use abi::{GcHeader, RootRange, Value};
use gc::{CollectionKind, Liveness};

use crate::error::PyResult;
use crate::layout::Gc;
use crate::list;
use crate::runtime::Rt;
use crate::typeobj::Type;

/// Direct subclasses by base, in creation order, held weakly.
#[derive(Default)]
pub struct Subclasses {
    /// Subclass headers by base header; `None` marks a dead or removed entry.
    rows: HashMap<NonNull<GcHeader>, Vec<Option<NonNull<GcHeader>>>>,
    /// Set when a subclass was added since the last sweep. Otherwise every class in the
    /// table is old, and a minor collection, which frees only young objects, has nothing
    /// to clear.
    added: bool,
}

impl Subclasses {
    /// Records `subclass` as a direct subclass of `base`, after the live ones.
    pub fn add(&mut self, base: Gc<Type>, subclass: Gc<Type>) {
        let row = self.rows.entry(header(base)).or_default();
        // Compacting only when the row would grow keeps adding amortised O(1): `object`'s
        // row holds every class without another base.
        if row.len() == row.capacity() {
            row.retain(Option::is_some);
            // At least half free again, so the next compaction is as far away.
            row.reserve(row.len());
        }
        row.push(Some(header(subclass)));
        self.added = true;
    }

    /// The live rows as `(base, subclasses in creation order)`, for a heap image (ADR 0213).
    pub(crate) fn image_rows(&self) -> Vec<(NonNull<GcHeader>, Vec<NonNull<GcHeader>>)> {
        self.rows
            .iter()
            .map(|(&base, row)| (base, row.iter().flatten().copied().collect()))
            .collect()
    }

    /// Restores the rows [`Self::image_rows`] captured, at their new addresses.
    pub(crate) fn image_restore(&mut self, rows: Vec<(NonNull<GcHeader>, Vec<NonNull<GcHeader>>)>) {
        self.rows = rows
            .into_iter()
            .map(|(base, row)| (base, row.into_iter().map(Some).collect()))
            .collect();
        self.added = true;
    }

    /// Forgets `subclass` as a direct subclass of `base` (a `__bases__` assignment).
    pub fn remove(&mut self, base: Gc<Type>, subclass: Gc<Type>) {
        if let Some(row) = self.rows.get_mut(&header(base))
            && let Some(entry) = row
                .iter_mut()
                .find(|entry| **entry == Some(header(subclass)))
        {
            *entry = None;
        }
    }

    /// The length of `base`'s row, cleared entries included. Positions stay stable until a
    /// subclass is added to `base`.
    pub fn row_len(&self, base: Gc<Type>) -> usize {
        self.rows.get(&header(base)).map_or(0, Vec::len)
    }

    /// The live subclass at `index` of `base`'s row; `None` for a cleared entry or past the
    /// row's end.
    pub fn get(&self, base: Gc<Type>, index: usize) -> Option<Gc<Type>> {
        let object = (*self.rows.get(&header(base))?.get(index)?)?;
        // SAFETY: the weak sweep clears every entry whose subclass dies, so a remaining
        // entry is a live type object.
        Some(unsafe { Gc::<Type>::from_header(object) })
    }

    /// Clears the entries of subclasses that die in this collection and drops the rows of
    /// bases that die. Part of the runtime's weak sweep: never allocates on the heap.
    pub fn sweep(&mut self, liveness: &Liveness<'_>) {
        if liveness.kind() == CollectionKind::Minor && !mem::take(&mut self.added) {
            return;
        }
        self.added = false;
        self.rows.retain(|&base, row| {
            if !liveness.is_object_live(base) {
                return false;
            }
            for entry in row.iter_mut() {
                if entry.is_some_and(|subclass| !liveness.is_object_live(subclass)) {
                    *entry = None;
                }
            }
            true
        });
    }
}

/// The table key of a type: its header.
const fn header(ty: Gc<Type>) -> NonNull<GcHeader> {
    // SAFETY: a `Gc` pointer is never null.
    unsafe { NonNull::new_unchecked(ty.as_ptr().cast::<GcHeader>()) }
}

/// Whether `found` holds for `ty` or for one of its live subclasses, at any depth. Never
/// allocates or runs Python; a class reached through several bases is asked again.
pub fn any_in_hierarchy(rt: &Rt, ty: Gc<Type>, found: &mut impl FnMut(Gc<Type>) -> bool) -> bool {
    if found(ty) {
        return true;
    }
    let table = &rt.shared().subclasses;
    (0..table.row_len(ty)).any(|index| table.get(ty, index).is_some_and(|subclass| any_in_hierarchy(rt, subclass, found)))
}

/// `type.__subclasses__()`: a new list of the live direct subclasses of `ty`.
pub fn list_of(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    let mut subclasses = Vec::new();
    for index in 0..rt.shared.get_mut().subclasses.row_len(ty) {
        if let Some(subclass) = rt.shared.get_mut().subclasses.get(ty, index) {
            subclasses.push(subclass.value(rt));
        }
    }
    // The table holds the classes only weakly: root the copies while the list is allocated
    // (G1).
    let mut roots = RootRange::new(subclasses.as_ptr(), subclasses.len());
    // SAFETY: `roots` stays on this frame until unlinked, and `subclasses` is not resized.
    unsafe { rt.th.link_roots(&raw mut roots) };
    let result = list::from_slice(rt, &subclasses);
    // SAFETY: linked above.
    unsafe { rt.th.unlink_roots(&raw mut roots) };
    result
}
