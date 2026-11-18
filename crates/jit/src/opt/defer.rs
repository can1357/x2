//! Store deferral (jit-ir.md §5.10).
//!
//! Stores a loop repeats into an object that lives across the
//! loop (a range iterator's `current`/`remaining`, an attribute updated in place) are removed
//! from the trace and written by the exits instead.
//!
//! A location (`FSTORE` through `FREF o f`, `ISTORE` through `IREF o i`) qualifies when the
//! trace has a `LOOP` and exactly two stores to it, one in the pre-roll (`s0` of `v0`) and its
//! copy in the body (`s1` of `v1`) with `PHI v0 v1` (or `v0 == v1`); `o` is a constant or a
//! pre-roll value that is no `PHI` and no allocation; and nothing after `s0` may observe the
//! location: no `CALLL`/`CALLA`/`CALLS`/`CALLG` (a helper or the interpreter could read it), no
//! load and no other store that may alias it (`opt::mem::alias`), and no allocation (a
//! collection there would read the object's stale memory, e.g. a list's `len`), and no later
//! snapshot holds a sunk or wide (`i64`) entry (its exit allocates). Nothing can collect
//! while a store is pending, so the collector never sees stale memory. Both stores
//! then get `RID_SINK` (no code), and every snapshot after `s0` gets a deferred-store entry at
//! the front of its map: `v0` up to `s1` (in the body the `PHI`'s current value), `v1` after
//! it. An exit writes those entries into memory (with the write barrier) before the
//! interpreter resumes, so memory is exactly as if the stores had run.

use super::mem::{Alias, Loc, alias_at, load_loc, store_loc};
use crate::ir::sunk::{exit_allocates, is_alloc};
use crate::ir::{Field, IrBuf, IrOp, IrRef, RID_NONE, RID_SINK, SnapEntry, StoreTarget};

/// One deferred location.
#[derive(Clone, Copy, Debug)]
struct Deferred {
    /// The object.
    object: IrRef,
    /// The field or inline slot.
    target: StoreTarget,
    /// The pre-roll store and its value.
    first: (IrRef, IrRef),
    /// The body store and its value.
    second: (IrRef, IrRef),
}

/// The object and target of a field or inline store, if it is one.
fn place(buf: &IrBuf, r: IrRef) -> Option<(IrRef, StoreTarget, Loc)> {
    let ins = buf.ins(r);
    let loc = match ins.op() {
        IrOp::FSTORE | IrOp::ISTORE => store_loc(buf, ins)?,
        _ => return None,
    };
    match loc {
        // A generator's image extent, state and resume pc stay in memory: an exit materialising
        // objects may collect over the image they describe (jit-ir.md §11.4).
        Loc::Field {
            field: Field::GenImageTop | Field::GenState | Field::GenPc,
            ..
        } => None,
        Loc::Field { obj, field } => Some((obj, StoreTarget::Field(field as u16), loc)),
        Loc::Inline { obj, index, .. } => Some((obj, StoreTarget::Inline(index), loc)),
        _ => None,
    }
}

/// Whether the instruction at `r` may observe memory at `loc` (other than the stores `own`).
fn observes(buf: &IrBuf, r: IrRef, loc: Loc, own: (IrRef, IrRef)) -> bool {
    let ins = buf.ins(r);
    match ins.op() {
        // A helper that reads only set and immutable memory sees a pending store only into a
        // set (jit-ir.md §5.10).
        IrOp::CALLL
            if crate::helpers::table()
                .get(usize::from(ins.op2))
                .is_some_and(|info| info.effects.reads_only_sets()) =>
        {
            matches!(loc, Loc::Field { field, .. } if field.name().starts_with("set."))
        }
        IrOp::CALLL | IrOp::CALLA | IrOp::CALLS | IrOp::CALLG => true,
        // A collection reads the object as memory has it (a list's `len` decides which items
        // it traces, an instance's `hdr.aux` its bound slots): no store may be pending there.
        op if is_alloc(op) => true,
        IrOp::FLOAD | IrOp::ALOAD | IrOp::ILOAD | IrOp::XLOAD => {
            load_loc(buf, ins).is_none_or(|other| alias_at(buf, loc, other, Some(r)) != Alias::No)
        }
        IrOp::FSTORE | IrOp::ASTORE | IrOp::ISTORE | IrOp::XSTORE => {
            r != own.0
                && r != own.1
                && store_loc(buf, ins)
                    .is_none_or(|other| alias_at(buf, loc, other, Some(r)) != Alias::No)
        }
        _ => false,
    }
}

/// Defers the qualifying loop stores to the exits (module docs); returns how many locations.
/// Does nothing on an assembled buffer, without a `LOOP`, or when nothing qualifies.
pub fn defer_stores(buf: &mut IrBuf) -> usize {
    if buf.assembled {
        return 0;
    }
    let refs: Vec<IrRef> = buf.inst_refs().collect();
    let Some(loop_ref) = refs.iter().copied().find(|r| buf.op(*r) == IrOp::LOOP) else {
        return 0;
    };
    let phis: Vec<(IrRef, IrRef)> = refs
        .iter()
        .filter(|r| buf.op(**r) == IrOp::PHI)
        .map(|r| (buf.ins(*r).ref1(), buf.ins(*r).ref2()))
        .collect();
    let already_sunk = |r: IrRef| buf.sink_tags && buf.ins(r).r() == RID_SINK;
    let mut groups: Vec<(IrRef, StoreTarget, Loc, Vec<IrRef>)> = Vec::new();
    for &r in &refs {
        if already_sunk(r) {
            continue;
        }
        let Some((object, target, loc)) = place(buf, r) else {
            continue;
        };
        match groups
            .iter_mut()
            .find(|(o, t, ..)| *o == object && *t == target)
        {
            Some(group) => group.3.push(r),
            None => groups.push((object, target, loc, vec![r])),
        }
    }
    let mut deferred = Vec::new();
    for (object, target, loc, stores) in groups {
        let &[s0, s1] = stores.as_slice() else {
            continue;
        };
        let invariant = object.is_const()
            || (object < loop_ref && !buf.ty(object).is_phi() && !is_alloc(buf.op(object)));
        if !(s0 < loop_ref && loop_ref < s1 && invariant) {
            continue;
        }
        let (v0, v1) = (buf.ins(s0).ref2(), buf.ins(s1).ref2());
        if v0 != v1 && !phis.contains(&(v0, v1)) {
            continue;
        }
        // An exit that allocates before writing its deferred stores (a sunk object, a wide
        // int's box) would collect over the same stale memory: no such entry may share a
        // snapshot with the deferred ones.
        let allocating_exit = buf
            .snaps()
            .iter()
            .enumerate()
            .any(|(n, snap)| snap.ins > s0 && exit_allocates(buf, buf.snap_entries(n as u32)));
        let blocked = allocating_exit
            || refs
                .iter()
                .filter(|r| **r > s0)
                .any(|&r| observes(buf, r, loc, (s0, s1)));
        if !blocked {
            deferred.push(Deferred {
                object,
                target,
                first: (s0, v0),
                second: (s1, v1),
            });
        }
    }
    if deferred.is_empty() {
        return 0;
    }
    if !buf.sink_tags {
        for &r in &refs {
            if let Some(ins) = buf.ins_mut(r) {
                ins.set_regsp(RID_NONE, 0);
            }
        }
        buf.sink_tags = true;
    }
    for d in &deferred {
        for store in [d.first.0, d.second.0] {
            if let Some(ins) = buf.ins_mut(store) {
                ins.set_regsp(RID_SINK, 0);
            }
        }
    }
    let starts: Vec<IrRef> = buf.snaps().iter().map(|snap| snap.ins).collect();
    let added = buf.prepend_snap_entries(|n| {
        let ins = starts[n as usize];
        deferred
            .iter()
            .filter(|d| d.first.0 < ins)
            .map(|d| {
                let value = if d.second.0 < ins {
                    d.second.1
                } else {
                    d.first.1
                };
                SnapEntry::store(d.object, d.target, value)
            })
            .collect()
    });
    if added.is_err() {
        // The maps did not change; keep the stores.
        for d in &deferred {
            for store in [d.first.0, d.second.0] {
                if let Some(ins) = buf.ins_mut(store) {
                    ins.set_regsp(RID_NONE, 0);
                }
            }
        }
        return 0;
    }
    deferred.len()
}

#[cfg(test)]
mod tests;
