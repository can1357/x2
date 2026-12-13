//! Store deferral (jit-ir.md §5.10).
//!
//! Stores a loop repeats into an object that lives across the
//! loop (a range iterator's `current`/`remaining`, an attribute updated in place) are removed
//! from the trace and written by the exits instead.
//!
//! A location (an object field, instance inline value, or constant dict entry/inline slot) qualifies when the
//! trace has a `LOOP` and stores to it on both sides of it, the last one of the pre-roll
//! (of `v0`) and the last one of the body (of `v1`) with `PHI v0 v1` (or `v0 == v1`); `o` is a
//! constant or a pre-roll value that is no `PHI` and no allocation; and nothing after the
//! first deferred store `s0` may observe the location: no `CALLL`/`CALLA`/`CALLS`/`CALLG` (a helper or the interpreter could read it), no
//! load and no other store that may alias it (`opt::mem::alias`), and no allocation (a
//! collection there would read the object's stale memory, e.g. a list's `len`), and no later
//! snapshot holds a sunk or wide (`i64`) entry (its exit allocates). Nothing can collect
//! while a store is pending, so the collector never sees stale memory. An inline value that
//! is only stored floats is the exception to the last two: its memory keeps the valid older
//! value, which the (non-moving) collector traces as it would have before the trace, and a
//! float needs no barrier; so allocations and allocating exits may come while it is pending.
//! Dict slots, including those storing floats, never get this exception: both addressing
//! forms require the guarded layout to remain live until the exit replays them. Eligible stores
//! then get `RID_SINK` (no code), and every snapshot after `s0` gets a deferred-store entry at
//! the front of its map: the value of the last store before it (in the body, up to the
//! body's first store, `v0`: the `PHI`'s current value). When something in the pre-roll does
//! observe the location (a load of another object's attribute before the guard that tells
//! the two objects apart), only the body's stores are deferred: the pre-roll writes memory,
//! `s0` is the body's first store, and the body's snapshots get the entries. At most
//! [`MAX_DEFERRED`] locations are deferred (each adds an entry to every later snapshot). An exit writes those entries into memory (with the write barrier) before the
//! interpreter resumes, so memory is exactly as if the stores had run.

use super::mem::{Alias, Loc, alias_at, list_presence_reads, load_loc, store_loc};
use crate::ir::sunk::exit_allocates;
use crate::ir::{Field, IrBuf, IrOp, IrRef, IrType, RID_NONE, RID_SINK, SnapEntry, StoreTarget};

/// Most locations of a trace whose stores are deferred.
pub const MAX_DEFERRED: usize = 32;

/// One deferred location.
#[derive(Clone, Debug)]
struct Deferred {
    /// The object.
    object: IrRef,
    /// The field or inline slot.
    target: StoreTarget,
    /// Its deferred stores in trace order, each with its value.
    stores: Vec<(IrRef, IrRef)>,
    /// When only the body's stores are deferred: `LOOP`, and the value the body starts with
    /// (the pre-roll's last, the `PHI`'s current value).
    body: Option<(IrRef, IrRef)>,
}

impl Deferred {
    /// The value memory would hold at a snapshot whose first instruction is `ins`: that of
    /// the last deferred store before it; `None` where no store is pending.
    fn value_at(&self, ins: IrRef) -> Option<IrRef> {
        let stored = self
            .stores
            .iter()
            .rev()
            .find_map(|&(store, value)| (store < ins).then_some(value));
        match self.body {
            // (The snapshot at `LOOP` covers the body's first guards.)
            Some((loop_ref, carried)) => (ins >= loop_ref).then_some(stored.unwrap_or(carried)),
            None => stored,
        }
    }
}

/// The object and target of a field, inline, or constant-offset dict-entry store, if it is one.
fn place(buf: &IrBuf, r: IrRef) -> Option<(IrRef, StoreTarget, Loc)> {
    let ins = buf.ins(r);
    let loc = match ins.op() {
        IrOp::FSTORE | IrOp::ISTORE | IrOp::ASTORE => store_loc(buf, ins)?,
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
        Loc::Item { .. } => crate::ir::sunk::dict_store(buf, ins)
            .filter(|&(_, target)| match target {
                StoreTarget::DictWord(word) => word <= 4095,
                StoreTarget::DictInline(slot) => Field::DictInlineValues.offset() / 8 + u32::from(slot) <= 4095,
                _ => false,
            })
            .map(|(obj, target)| (obj, target, loc)),
        _ => None,
    }
}

/// The identity guards of a trace: `(a, b, guard)` for every guard `NE a b` on two heap
/// refs. (The pass runs in register mode, where `opt::mem` cannot walk the `NE` chain.)
fn identity_guards(buf: &IrBuf, refs: &[IrRef]) -> Vec<(IrRef, IrRef, IrRef)> {
    refs.iter()
        .filter_map(|&r| {
            let ins = buf.ins(r);
            let (a, b) = (ins.ref1(), ins.ref2());
            let heap = |x: IrRef| buf.ty(x).is_heap();
            (ins.op() == IrOp::NE && ins.t.is_guard() && heap(a) && heap(b)).then_some((a, b, r))
        })
        .collect()
}

/// Whether the access `other` at `r` may touch `loc`: `opt::mem`'s answer, and for the same
/// field or inline value of two objects, `No` after a guard that they are two (jit-ir.md
/// §5.5 "Identity guards": the refs are SSA values, so the guard holds from there on, and a
/// body copy of a guard on loop-carried refs stands before the body's accesses).
fn may_touch(
    buf: &IrBuf,
    guards: &[(IrRef, IrRef, IrRef)],
    loc: Loc,
    other: Loc,
    r: IrRef,
) -> bool {
    if alias_at(buf, loc, other, Some(r)) == Alias::No {
        return false;
    }
    let (a, b) = match (loc, other) {
        (
            Loc::Inline {
                obj: a, index: i, ..
            },
            Loc::Inline {
                obj: b, index: j, ..
            },
        ) if i == j => (a, b),
        (Loc::Field { obj: a, field: f }, Loc::Field { obj: b, field: g }) if f == g => (a, b),
        (Loc::Item { base: ba, .. }, Loc::Item { base: bb, .. }) => {
            let (ia, ib) = (buf.ins(ba), buf.ins(bb));
            if ia.op() == ib.op() && ia.op2 == ib.op2
                && matches!((ia.op(), Field::from_u16(ia.op2)),
                    (IrOp::FLOAD, Some(Field::DictEntries)) | (IrOp::FREF, Some(Field::DictInlineValues)))
            {
                (ia.ref1(), ib.ref1())
            } else {
                return true;
            }
        }
        _ => return true,
    };
    !guards
        .iter()
        .any(|&(x, y, guard)| guard < r && ((x, y) == (a, b) || (x, y) == (b, a)))
}

/// Pre-classified memory observer in the trace (excluding unconditional blockers and
/// allocations, which are tracked by their latest ref alone), so `load_loc`, `store_loc` and
/// helper metadata are decoded once per instruction instead of once per candidate location.
#[derive(Clone, Copy)]
enum Observer {
    SetOnly,
    ListPresence(IrRef),
    Dprobe,
    Load(Option<Loc>),
    Store(Option<Loc>),
}

/// Whether the classified observer `obs` at `r` may observe memory at `loc` (other than the
/// stores `own`).
fn observes(
    buf: &IrBuf,
    guards: &[(IrRef, IrRef, IrRef)],
    r: IrRef,
    obs: Observer,
    loc: Loc,
    own: &[IrRef],
) -> bool {
    match obs {
        Observer::SetOnly => {
            matches!(loc, Loc::Field { field, .. } if field.name().starts_with("set."))
        }
        Observer::Dprobe => matches!(loc, Loc::Item { .. }),
        Observer::ListPresence(list) => list_presence_reads(buf, list, loc),
        Observer::Load(other) => other.is_none_or(|other| may_touch(buf, guards, loc, other, r)),
        Observer::Store(other) => {
            !own.contains(&r)
                && other.is_none_or(|other| {
                    // Any write to `dict.entries` can replace the buffer a deferred
                    // `DictWord` targets.
                    (matches!(loc, Loc::Item { .. })
                        && matches!(
                            other,
                            Loc::Field {
                                field: Field::DictEntries,
                                ..
                            }
                        ))
                        || may_touch(buf, guards, loc, other, r)
                })
        }
    }
}

/// A snapshot describes memory at the *start* of its instruction range. A guard after a
/// store but still in that range would replay the previous value (or no value at all).
fn guard_before_next_snapshot(buf: &IrBuf, store: IrRef) -> bool {
    let snaps = buf.snaps();
    let next = snaps.partition_point(|snap| snap.ins <= store);
    let end = snaps.get(next).map_or(buf.nins(), |snap| snap.ins);
    (store.0 + 1..end.0).any(|r| buf.ty(IrRef(r)).is_guard())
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
    let mut candidates = Vec::new();
    for (object, target, loc, stores) in groups {
        let (Some(&s0), Some(&last)) = (stores.first(), stores.last()) else {
            continue;
        };
        // (The stores are in trace order: the last one before `LOOP` ends the pre-roll's.)
        let Some(&before) = stores.iter().rev().find(|&&store| store < loop_ref) else {
            continue;
        };
        let invariant = object.is_const()
            || (object < loop_ref && !buf.ty(object).is_phi() && !buf.op(object).is_sinkable());
        if !(loop_ref < last && invariant) {
            continue;
        }
        let (v0, v1) = (buf.ins(before).ref2(), buf.ins(last).ref2());
        if v0 != v1 && !phis.contains(&(v0, v1)) {
            continue;
        }
        candidates.push((object, target, loc, stores, s0, v0));
    }
    if candidates.is_empty() {
        return 0;
    }
    let guards = identity_guards(buf, &refs);
    // What every location's check below asks of the whole trace, once: the start of the
    // last snapshot whose exit allocates, the latest unconditional/allocating observer, and
    // the remaining memory observers pre-classified in trace order.
    let last_allocating_exit = buf
        .snaps()
        .iter()
        .enumerate()
        .rev()
        .find(|&(n, _)| exit_allocates(buf, buf.snap_entries(n as u32)))
        .map(|(_, snap)| snap.ins);
    let mut last_always: Option<IrRef> = None;
    let mut last_alloc: Option<IrRef> = None;
    let mut observers: Vec<(IrRef, Observer)> = Vec::new();
    for &r in &refs {
        let ins = buf.ins(r);
        match ins.op() {
            // A helper that reads only set and immutable memory sees a pending store only into a
            // set (jit-ir.md §5.10).
            IrOp::CALLL
                if crate::helpers::table()
                    .get(usize::from(ins.op2))
                    .is_some_and(|info| info.effects.reads_only_sets()) =>
            {
                observers.push((r, Observer::SetOnly));
            }
            IrOp::CALLL | IrOp::CALLA | IrOp::CALLS | IrOp::CALLG | IrOp::LREV | IrOp::TPROBE => {
                last_always = Some(r);
            }
            op if op.is_atomic() => {
                last_always = Some(r);
            }
            // `DPROBE` reads a dict's entries buffer (keys/hashes, never values, but conservative
            // against any dict-entry deferral if the probe could alias).
            IrOp::DPROBE => observers.push((r, Observer::Dprobe)),
            IrOp::LPRESENT => observers.push((r, Observer::ListPresence(ins.ref1()))),
            // A collection reads the object as memory has it (a list's `len` decides which items
            // it traces, an instance's `hdr.aux` its bound slots): no store may be pending there.
            op if op.is_sinkable() => last_alloc = Some(r),
            IrOp::FLOAD | IrOp::ALOAD | IrOp::ILOAD | IrOp::XLOAD => {
                observers.push((r, Observer::Load(load_loc(buf, ins))));
            }
            op if op.is_memory_store() => {
                observers.push((r, Observer::Store(store_loc(buf, ins))));
            }
            _ => {}
        }
    }
    let mut deferred = Vec::new();
    for (object, target, loc, stores, s0, v0) in candidates {
        if deferred.len() == MAX_DEFERRED {
            break;
        }
        // An inline value only ever stored floats keeps a valid older value in memory.
        let tolerant = matches!(loc, Loc::Inline { .. })
            && stores
                .iter()
                .all(|&store| buf.ty(buf.ins(store).ref2()).base() == IrType::FLT);
        // Whether the stores `own` can be pending from instruction `from` on: nothing after
        // it observes the location, and no exit after it allocates before writing its
        // deferred stores (a sunk object, a wide int's box: it would collect over the same
        // stale memory).
        let pending = |own: &[IrRef], from: IrRef| {
            let blocked_always = last_always.is_some_and(|r| r > from);
            let blocked_alloc = !tolerant
                && (last_alloc.is_some_and(|r| r > from)
                    || last_allocating_exit.is_some_and(|ins| ins > from));
            !blocked_always
                && !blocked_alloc
                && !own.iter().any(|&store| guard_before_next_snapshot(buf, store))
                && !observers[observers.partition_point(|&(r, _)| r <= from)..]
                    .iter()
                    .any(|&(r, obs)| observes(buf, &guards, r, obs, loc, own))
        };
        let valued = |own: &[IrRef]| -> Vec<(IrRef, IrRef)> {
            own.iter()
                .map(|&store| (store, buf.ins(store).ref2()))
                .collect()
        };
        let inside: Vec<IrRef> = stores.iter().copied().filter(|&r| r > loop_ref).collect();
        if pending(&stores, s0) {
            deferred.push(Deferred {
                object,
                target,
                stores: valued(&stores),
                body: None,
            });
        // (From `LOOP` itself: its snapshot covers the body's first guards.)
        } else if pending(&inside, IrRef(loop_ref.0 - 1)) {
            deferred.push(Deferred {
                object,
                target,
                stores: valued(&inside),
                body: Some((loop_ref, v0)),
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
        for &(store, _) in &d.stores {
            if let Some(ins) = buf.ins_mut(store) {
                ins.set_regsp(RID_SINK, 0);
            }
        }
    }
    let starts: Vec<IrRef> = buf.snaps().iter().map(|snap| snap.ins).collect();
    let added = buf.prepend_snap_entries_with(|n, map| {
        let ins = starts[n as usize];
        for d in &deferred {
            if let Some(value) = d.value_at(ins) {
                map.push(SnapEntry::store(d.object, d.target, value));
            }
        }
    });
    if added.is_err() {
        // The maps did not change; keep the stores.
        for d in &deferred {
            for &(store, _) in &d.stores {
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
