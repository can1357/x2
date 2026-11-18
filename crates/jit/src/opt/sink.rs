//! Allocation and store sinking (LuaJIT `lj_opt_sink.c`, jit-study.md §1.6).
//!
//! An allocation that nothing but snapshots, stores into itself and other sunk allocations
//! uses is removed from the trace together with its stores and write barriers; exits that
//! restore it materialise it from its sunk stores (`ir::sunk`, jit-ir.md §5.6).
//!
//! **Mark** (backwards over the IR, after DCE and loop optimisation): a store into an
//! allocation at a constant location ([`store_target`]) marks nothing yet, and its value is
//! marked once its owner is (nested sinking; a `NEWITER`'s sequence likewise); any other store
//! marks its address and its value; address computations (`FREF`, `AREF`, `IREF`, `FLOAD
//! list.items`) mark their operands only when they are themselves marked (used by a load or
//! another escaping use); write barriers mark nothing; a `PHI` of two allocations of the same
//! shape is remembered; every other instruction marks its operands (so a `USE` keeps an
//! allocation whose death is observable, jit-ir.md §5.6). Without a `LOOP`, the last
//! snapshot's values are marked too (the trace's end links through it).
//!
//! **PHIs**: two allocations joined by a `PHI` are sunk only together, only when neither is
//! marked and their stores correspond (same locations in the same order, each pair of values
//! equal or joined by a `PHI` themselves): an exit in the loop body that restores the pre-roll
//! allocation (the previous iteration's object) replays the pre-roll stores, whose values then
//! hold the previous iteration's. Otherwise both are marked. Owners and PHI pairs propagate
//! marks until stable.
//!
//! **Sweep**: unmarked allocations, their stores, their barriers and the `PHI`s joining them
//! get register `RID_SINK`, every other instruction `RID_NONE`; snapshot entries of sunk
//! allocations get `SINK`; the buffer enters register mode (`sink_tags`). When nothing is sunk
//! the buffer is unchanged.
//!
//! Values a `CALLG` writes back into the frame (its snapshot's entries) never sink: the step
//! runs the interpreter on real objects.

use super::mem::{Alias, Loc, alias_at, load_loc, store_loc};
use crate::ir::sunk::{image_slot, is_alloc, store_target};
use crate::ir::{
    Field, IrBuf, IrIns, IrOp, IrRef, Operand, REF_BIAS, RID_NONE, RID_SINK, SnapEntry,
};

/// Whether the recorder runs the pass (exits materialise sunk objects, jit-ir.md §5.6).
pub const ENABLED: bool = true;

/// The instruction index of `r` when it is a recorded instruction.
fn index(r: u16) -> Option<usize> {
    (r >= REF_BIAS + 2).then(|| (r - REF_BIAS) as usize)
}

/// Marks instruction `r` (constants, `BASE`, `TH` and operand 0 are ignored).
fn mark(marked: &mut [bool], r: u16) {
    if let Some(slot) = index(r).and_then(|i| marked.get_mut(i)) {
        *slot = true;
    }
}

/// True when `r` is marked; unmarked for refs that are not recorded instructions.
fn is_marked(marked: &[bool], r: IrRef) -> bool {
    index(r.0).is_some_and(|i| marked.get(i).copied().unwrap_or(true))
}

/// Marks the reference operands of `ins`.
fn mark_operands(marked: &mut [bool], ins: IrIns) {
    let info = ins.op().info();
    if info.op1 == Operand::Ref {
        mark(marked, ins.op1);
    }
    if info.op2 == Operand::Ref {
        mark(marked, ins.op2);
    }
}

/// True for `a` and `b` allocations of the same opcode and shape (iterators over the same
/// sequence, or over two joined by a `PHI` of `phis`).
fn same_shape(buf: &IrBuf, a: IrRef, b: IrRef, phis: &[(IrRef, IrRef)]) -> bool {
    let (x, y) = (buf.ins(a), buf.ins(b));
    !a.is_const()
        && !b.is_const()
        && is_alloc(x.op())
        && x.op() == y.op()
        && (x.op1 == y.op1
            || (x.op() == IrOp::NEWITER && phis.contains(&(x.ref1(), y.ref1())))
            || (x.op() == IrOp::VSTR
                && crate::ir::sunk::format_args(buf, x.ref1()).map(|args| args[0])
                    == crate::ir::sunk::format_args(buf, y.ref1()).map(|args| args[0])))
        && x.op2 == y.op2
}

/// The stores into `alloc` between `alloc` and `end`, as `(target, value)` in order.
fn stores_of(buf: &IrBuf, alloc: IrRef, end: IrRef) -> Vec<(crate::ir::sunk::SunkTarget, IrRef)> {
    let mut out = Vec::new();
    let mut r = IrRef(alloc.0 + 1);
    while r < end {
        let ins = buf.ins(r);
        if let Some((owner, target)) = store_target(buf, ins)
            && owner == alloc
        {
            out.push((target, ins.ref2()));
        }
        r = IrRef(r.0 + 1);
    }
    out
}

/// Whether the pre-roll allocation `left` and the body allocation `right` of a `PHI` have
/// corresponding stores (module docs).
fn stores_correspond(
    buf: &IrBuf,
    left: IrRef,
    right: IrRef,
    loop_ref: IrRef,
    phis: &[(IrRef, IrRef)],
) -> bool {
    let pre = stores_of(buf, left, loop_ref);
    let body = stores_of(buf, right, buf.nins());
    pre.len() == body.len()
        && pre
            .iter()
            .zip(&body)
            .all(|((ta, va), (tb, vb))| ta == tb && (va == vb || phis.contains(&(*va, *vb))))
}

/// The value entries of a snapshot map, skipping frame and generator markers and their data
/// words; each with whether it is an image slot (after a generator marker).
fn value_entries(entries: &[SnapEntry]) -> impl Iterator<Item = (bool, SnapEntry)> + '_ {
    let mut index = 0;
    let mut image = false;
    core::iter::from_fn(move || {
        while let Some(entry) = entries.get(index) {
            if entry.is_frame() {
                image |= entry.is_gen();
                index += 2;
            } else {
                index += 1;
                return Some((image, *entry));
            }
        }
        None
    })
}

/// The allocation `r` is, or boxes (`BOX a` of an allocation `a`: the allocation as a
/// `Value`); otherwise `r`.
fn unboxed(buf: &IrBuf, r: IrRef) -> IrRef {
    if !r.is_const() && buf.op(r) == IrOp::BOX {
        let inner = buf.ins(r).ref1();
        if is_alloc_ref(buf, inner) {
            return inner;
        }
    }
    r
}

/// True when `r` is an allocation (not a constant).
fn is_alloc_ref(buf: &IrBuf, r: IrRef) -> bool {
    !r.is_const() && r >= IrRef::FIRST && is_alloc(buf.op(r))
}

/// Marks `r` and, for a box of an allocation, the allocation; true when that marked
/// something new.
fn mark_value(buf: &IrBuf, marked: &mut [bool], r: IrRef) -> bool {
    let inner = unboxed(buf, r);
    let before = is_marked(marked, r) && is_marked(marked, inner);
    mark(marked, r.0);
    mark(marked, inner.0);
    !before && is_marked(marked, r) && is_marked(marked, inner)
}

/// A value stored into (or the sequence of) an allocation: it escapes only if `owner` does;
/// `at` is the store (the allocation for a sequence), replayed by exits after it.
#[derive(Clone, Copy, Debug)]
struct Nested {
    /// The allocation stored into.
    owner: IrRef,
    /// The stored value.
    value: IrRef,
    /// The store.
    at: IrRef,
}

/// A generator image slot that carries a loop's allocation (jit-ir.md §11.4): its two stores
/// become deferred stores of the sunk allocations.
#[derive(Clone, Copy, Debug)]
struct Carrier {
    /// The generator (loop-invariant).
    generator: IrRef,
    /// The image slot.
    slot: u16,
    /// The pre-roll store.
    first: IrRef,
    /// The body store.
    second: IrRef,
    /// The allocation the pre-roll store's value is (or boxes).
    left: IrRef,
    /// The allocation the body store's value is (or boxes).
    right: IrRef,
}

impl Carrier {
    /// The allocation the carrier's deferred entry of snapshot `n` names, when the snapshot
    /// needs one: it comes after the first store, and no marker of the generator lists the
    /// slot or leaves it dead ([`image_covered`]); the right allocation after the second
    /// store, the left one (in the body the previous iteration's) before it.
    fn entry(&self, buf: &IrBuf, n: usize) -> Option<IrRef> {
        let snap = buf.snaps()[n];
        if snap.ins <= self.first
            || snap.is_sync()
            || image_covered(buf.snap_entries(n as u32), self.generator, self.slot)
        {
            return None;
        }
        Some(if snap.ins > self.second {
            self.right
        } else {
            self.left
        })
    }
}

/// Whether a snapshot map restores image slot `slot` of `generator` itself or leaves it dead:
/// a marker of the generator whose image top is at or below the slot (no instruction reads
/// it before writing it, `Code::live_top`), or one that lists the slot (an exit writes the
/// marker's entries after its deferred stores, a head likewise).
fn image_covered(entries: &[SnapEntry], generator: IrRef, slot: u16) -> bool {
    let mut index = 0;
    let mut inside = false;
    while let Some(entry) = entries.get(index) {
        if entry.is_frame() {
            inside = entry.is_gen() && entry.value() == generator;
            let data = entries.get(index + 1).map_or(0, |word| word.0);
            if inside && crate::ir::FrameData(data).nargs() <= slot {
                return true;
            }
            index += 2;
            continue;
        }
        if inside && !entry.is_store() && entry.slot() == u32::from(slot) {
            return true;
        }
        index += 1;
    }
    false
}

/// Whether a snapshot map has a generator marker.
fn has_generator_marker(entries: &[SnapEntry]) -> bool {
    let mut index = 0;
    while let Some(entry) = entries.get(index) {
        if entry.is_frame() {
            if entry.is_gen() {
                return true;
            }
            index += 2;
        } else {
            index += 1;
        }
    }
    false
}

/// Whether an exit through snapshot `n` that carries the deferred store of image slot `slot`
/// of `generator` (the snapshot comes after `store` and does not restore the slot itself,
/// [`image_covered`]) would also restore inlined generator frames. Such exits are the hot
/// side exits of generator pipelines; materialising the carried object there through the
/// unsink handler costs more than the allocations the loop saves (jit-ir.md §11.4), so a
/// carrier never puts its store there.
pub(crate) fn generator_exit_needs(
    buf: &IrBuf,
    n: usize,
    store: IrRef,
    generator: IrRef,
    slot: u16,
) -> bool {
    let snap = buf.snaps()[n];
    let entries = buf.snap_entries(n as u32);
    snap.ins > store
        && !snap.is_sync()
        && has_generator_marker(entries)
        && !image_covered(entries, generator, slot)
}

/// The generator image stores that may carry an allocation (jit-ir.md §11.4): a slot of a
/// loop-invariant generator stored exactly twice, in the pre-roll and in the body, each time
/// an allocation (or its box) made before the store, the two of one opcode; the slot read by an
/// `ALOAD` before the first store (it holds a valid reference below the image top), every
/// store that may write the generator's `gen.image_top` a constant above the slot (it stays
/// traced), and nothing after the first store may read the slot (no call, no load or other
/// store that may alias it).
fn carriers(buf: &IrBuf, refs: &[IrRef], loop_ref: IrRef) -> Vec<Carrier> {
    let mut groups: Vec<((IrRef, u16), Vec<IrRef>)> = Vec::new();
    for &r in refs {
        if let Some(place) = image_slot(buf, buf.ins(r)) {
            match groups.iter_mut().find(|(other, _)| *other == place) {
                Some((_, stores)) => stores.push(r),
                None => groups.push((place, vec![r])),
            }
        }
    }
    groups
        .into_iter()
        .filter_map(|((generator, slot), stores)| {
            let &[first, second] = stores.as_slice() else {
                return None;
            };
            let carrier = Carrier {
                generator,
                slot,
                first,
                second,
                left: unboxed(buf, buf.ins(first).ref2()),
                right: unboxed(buf, buf.ins(second).ref2()),
            };
            carrier_qualifies(buf, refs, loop_ref, carrier).then_some(carrier)
        })
        .collect()
}

/// The conditions of [`carriers`] beyond the two stores.
fn carrier_qualifies(buf: &IrBuf, refs: &[IrRef], loop_ref: IrRef, c: Carrier) -> bool {
    let allocations = is_alloc_ref(buf, c.left)
        && is_alloc_ref(buf, c.right)
        && buf.op(c.left) == buf.op(c.right)
        && c.left < c.first
        && c.first < loop_ref
        && loop_ref < c.right
        && c.right < c.second;
    let g = c.generator;
    let invariant = g.is_const() || (g < loop_ref && !buf.ty(g).is_phi() && !is_alloc(buf.op(g)));
    if !allocations || !invariant {
        return false;
    }
    let Some(slot) = store_loc(buf, buf.ins(c.first)) else {
        return false;
    };
    let loaded = refs.iter().any(|&r| {
        r < c.first
            && buf.op(r) == IrOp::ALOAD
            && load_loc(buf, buf.ins(r))
                .is_some_and(|loc| alias_at(buf, slot, loc, None) == Alias::Must)
    });
    if !loaded {
        return false;
    }
    let top = Loc::Field {
        obj: g,
        field: Field::GenImageTop,
    };
    refs.iter().all(|&r| {
        let ins = buf.ins(r);
        let op = ins.op();
        if r == c.first || r == c.second {
            return true;
        }
        let stored = matches!(
            op,
            IrOp::FSTORE | IrOp::ASTORE | IrOp::ISTORE | IrOp::XSTORE
        )
        .then(|| store_loc(buf, ins));
        if let Some(loc) = stored
            && loc.is_none_or(|loc| alias_at(buf, top, loc, Some(r)) != Alias::No)
        {
            let value = ins.ref2();
            return buf.op(value) == IrOp::K32
                && buf
                    .const_raw(value)
                    .is_some_and(|top| top > u64::from(c.slot));
        }
        if r <= c.first {
            return true;
        }
        match op {
            IrOp::CALLL | IrOp::CALLA | IrOp::CALLS | IrOp::CALLG => false,
            IrOp::FLOAD | IrOp::ALOAD | IrOp::ILOAD | IrOp::XLOAD => {
                load_loc(buf, ins).is_some_and(|loc| alias_at(buf, slot, loc, Some(r)) == Alias::No)
            }
            _ => match stored {
                Some(loc) => loc.is_some_and(|loc| alias_at(buf, slot, loc, Some(r)) == Alias::No),
                None => true,
            },
        }
    })
}

/// The guards each snapshot covers.
fn snapshot_guards(buf: &IrBuf, refs: &[IrRef]) -> Vec<Vec<IrRef>> {
    let mut out = vec![Vec::new(); buf.snaps().len()];
    for &r in refs {
        if buf.ins(r).t.is_guard()
            && let Some(n) = buf.snapshot_at(r)
            && let Some(list) = out.get_mut(n as usize)
        {
            list.push(r);
        }
    }
    out
}

/// What exits through the loop body materialise, for the current marks.
struct Reach<'a> {
    /// The trace.
    buf: &'a IrBuf,
    /// Stored values and sequences of allocations.
    nested: &'a [Nested],
    /// The image carriers.
    carriers: &'a [Carrier],
    /// Whether a guard of the loop body can exit through each snapshot (a guard after `LOOP`
    /// other than that of an allocation that sinks; the loop snapshot covers the body's
    /// first guards, and its refs are the loop-carried values there).
    body: Vec<bool>,
}

impl Reach<'_> {
    /// The snapshots a guard of the loop body can exit through.
    fn body_exits(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.body.len()).filter(|&n| self.body[n])
    }

    /// Whether an exit through a taken snapshot of the loop body may materialise allocation
    /// `target` (a pre-roll allocation there is the previous iteration's object of its
    /// pair): a value entry or a carrier entry names it, or a store into (or the sequence of)
    /// an object those reach before the snapshot.
    fn body_reaches(&self, target: IrRef) -> bool {
        let buf = self.buf;
        self.body_exits().any(|n| {
            let limit = buf.snaps()[n].ins;
            let mut queue: Vec<IrRef> = value_entries(buf.snap_entries(n as u32))
                .map(|(_, entry)| unboxed(buf, entry.value()))
                .chain(self.carriers.iter().filter_map(|c| c.entry(buf, n)))
                .filter(|r| is_alloc_ref(buf, *r))
                .collect();
            let mut seen: Vec<IrRef> = Vec::new();
            while let Some(r) = queue.pop() {
                if r == target {
                    return true;
                }
                if seen.contains(&r) {
                    continue;
                }
                seen.push(r);
                queue.extend(
                    self.nested
                        .iter()
                        .filter(|edge| edge.owner == r && edge.at < limit)
                        .map(|edge| unboxed(buf, edge.value))
                        .filter(|value| is_alloc_ref(buf, *value)),
                );
            }
            false
        })
    }

    /// Whether a taken body exit before the carrier's second store writes its left
    /// allocation (the previous iteration's object) into the slot.
    fn left_in_body(&self, c: &Carrier) -> bool {
        self.body_exits()
            .any(|n| c.entry(self.buf, n) == Some(c.left))
    }
}

/// Whether an exit can leave through snapshot `n` once the unmarked allocations sink (the
/// guards of a sunk allocation emit no code); `end` for the last snapshot of a trace without
/// `LOOP` (its tail exit).
fn is_taken(buf: &IrBuf, marked: &[bool], guards: &[Vec<IrRef>], n: usize, end: bool) -> bool {
    end || guards[n]
        .iter()
        .any(|&g| !is_alloc(buf.op(g)) || is_marked(marked, g))
}

/// Sinks the allocations nothing but snapshots and their own stores use (module docs);
/// returns how many were sunk. Does nothing in register mode or without allocations.
pub fn sink(buf: &mut IrBuf) -> usize {
    if buf.regsp_mode() {
        return 0;
    }
    let refs: Vec<IrRef> = buf.inst_refs().collect();
    if !refs.iter().any(|r| is_alloc(buf.op(*r))) {
        return 0;
    }
    let count = refs.len();
    let nsnap = buf.snaps().len();
    let mut marked = vec![false; count];
    let loop_ref = refs.iter().copied().find(|r| buf.op(*r) == IrOp::LOOP);
    let last = loop_ref.is_none().then(|| nsnap.checked_sub(1)).flatten();
    if let Some(last) = last {
        for (_, entry) in value_entries(buf.snap_entries(last as u32)) {
            mark_value(buf, &mut marked, entry.value());
        }
    }
    for &r in &refs {
        if buf.op(r) == IrOp::CALLG
            && let Some(n) = buf.snapshot_at(r)
        {
            for (_, entry) in value_entries(buf.snap_entries(n)) {
                mark_value(buf, &mut marked, entry.value());
            }
        }
    }
    let carriers = loop_ref.map_or_else(Vec::new, |loop_ref| carriers(buf, &refs, loop_ref));
    let guards = snapshot_guards(buf, &refs);
    let mut all_phis = Vec::new();
    let mut alloc_phis = Vec::new();
    let mut nested: Vec<Nested> = Vec::new();
    for &r in refs.iter().rev() {
        let ins = buf.ins(r);
        let marked_here = is_marked(&marked, r);
        match ins.op() {
            IrOp::NOP | IrOp::OBAR | IrOp::ABAR => {}
            IrOp::NEWITER => nested.push(Nested {
                owner: r,
                value: ins.ref1(),
                at: r,
            }),
            op if is_alloc(op) => {}
            // An image store that may carry its value (jit-ir.md §11.4): the value escapes only
            // when the carrier is given up.
            _ if carriers.iter().any(|c| c.first == r || c.second == r) => {}
            IrOp::FSTORE | IrOp::ASTORE | IrOp::ISTORE | IrOp::XSTORE => {
                if let Some((owner, _)) = store_target(buf, ins) {
                    nested.push(Nested {
                        owner,
                        value: ins.ref2(),
                        at: r,
                    });
                } else {
                    mark(&mut marked, ins.op1);
                    mark(&mut marked, ins.op2);
                }
            }
            IrOp::FREF | IrOp::AREF | IrOp::IREF => {
                if marked_here {
                    mark_operands(&mut marked, ins);
                }
            }
            IrOp::FLOAD if ins.op2 == Field::ListItems as u16 => {
                if marked_here {
                    mark_operands(&mut marked, ins);
                }
            }
            // A box of an allocation is the allocation as a `Value`: it escapes with the box.
            IrOp::BOX if is_alloc_ref(buf, ins.ref1()) => {
                if marked_here {
                    mark_operands(&mut marked, ins);
                }
            }
            IrOp::PHI => {
                all_phis.push((ins.ref1(), ins.ref2()));
                let (left, right) = (unboxed(buf, ins.ref1()), unboxed(buf, ins.ref2()));
                if is_alloc_ref(buf, left)
                    && is_alloc_ref(buf, right)
                    && buf.op(left) == buf.op(right)
                {
                    alloc_phis.push((left, right));
                } else {
                    mark_operands(&mut marked, ins);
                }
            }
            _ => mark_operands(&mut marked, ins),
        }
    }
    if loop_ref.is_none() {
        for &(left, right) in &alloc_phis {
            mark(&mut marked, left.0);
            mark(&mut marked, right.0);
        }
    }
    let strict = |left: IrRef, right: IrRef, loop_ref: IrRef| {
        same_shape(buf, left, right, &all_phis)
            && stores_correspond(buf, left, right, loop_ref, &all_phis)
    };
    loop {
        let mut changed = false;
        let taken: Vec<bool> = (0..nsnap)
            .map(|n| is_taken(buf, &marked, &guards, n, last == Some(n)))
            .collect();
        // Image slots after a generator marker are written into the generator by the exit,
        // which does not materialise sunk objects there: a taken snapshot's never sink.
        for n in (0..nsnap).filter(|&n| taken[n]) {
            for (image, entry) in value_entries(buf.snap_entries(n as u32)) {
                if image {
                    changed |= mark_value(buf, &mut marked, entry.value());
                }
            }
        }
        for edge in &nested {
            if is_marked(&marked, edge.owner) {
                changed |= mark_value(buf, &mut marked, edge.value);
            }
        }
        if let Some(loop_ref) = loop_ref {
            let body = guards
                .iter()
                .map(|covered| {
                    covered
                        .iter()
                        .any(|&g| g > loop_ref && (!is_alloc(buf.op(g)) || is_marked(&marked, g)))
                })
                .collect();
            let reach = Reach {
                buf,
                nested: &nested,
                carriers: &carriers,
                body,
            };
            for &(left, right) in &alloc_phis {
                let (ml, mr) = (is_marked(&marked, left), is_marked(&marked, right));
                if ml && mr {
                    continue;
                }
                // A pair whose left allocation no body exit materialises sinks without
                // corresponding stores (§11.4): the previous iteration's object is never
                // rebuilt, and stores into it are never replayed.
                if ml || mr || (!strict(left, right, loop_ref) && reach.body_reaches(left)) {
                    changed |= mark_value(buf, &mut marked, left);
                    changed |= mark_value(buf, &mut marked, right);
                }
            }
            for c in &carriers {
                let (ml, mr) = (is_marked(&marked, c.left), is_marked(&marked, c.right));
                if ml && mr {
                    continue;
                }
                let paired =
                    alloc_phis.contains(&(c.left, c.right)) && strict(c.left, c.right, loop_ref);
                let slow = (0..nsnap).any(|n| {
                    taken[n] && generator_exit_needs(buf, n, c.first, c.generator, c.slot)
                });
                if ml || mr || slow || (reach.left_in_body(c) && !paired) {
                    changed |= mark_value(buf, &mut marked, c.left);
                    changed |= mark_value(buf, &mut marked, c.right);
                }
            }
        }
        if !changed {
            break;
        }
    }
    let sunk_alloc = |r: IrRef| is_alloc_ref(buf, r) && !is_marked(&marked, r);
    let kept: Vec<Carrier> = carriers
        .iter()
        .copied()
        .filter(|c| sunk_alloc(c.left) && sunk_alloc(c.right))
        .collect();
    let tags: Vec<u8> = refs
        .iter()
        .map(|&r| {
            let ins = buf.ins(r);
            let sunk = match ins.op() {
                op if is_alloc(op) => sunk_alloc(r),
                IrOp::FSTORE | IrOp::ASTORE | IrOp::ISTORE => {
                    kept.iter().any(|c| c.first == r || c.second == r)
                        || store_target(buf, ins).is_some_and(|(owner, _)| sunk_alloc(owner))
                }
                IrOp::OBAR | IrOp::ABAR => sunk_alloc(ins.ref1()),
                IrOp::BOX => !is_marked(&marked, r) && sunk_alloc(ins.ref1()),
                // A PHI of a sunk pair gets no register either (LuaJIT `sink_sweep_ins`):
                // the assembler would otherwise assign registers to the sunk operands.
                IrOp::PHI => sunk_alloc(unboxed(buf, ins.ref2())),
                _ => false,
            };
            if sunk { RID_SINK } else { RID_NONE }
        })
        .collect();
    let sunk_refs: Vec<IrRef> = refs
        .iter()
        .zip(&tags)
        .filter(|(r, tag)| **tag == RID_SINK && is_alloc(buf.op(**r)))
        .map(|(r, _)| *r)
        .collect();
    if sunk_refs.is_empty() {
        return 0;
    }
    if !kept.is_empty() {
        // The carriers' deferred stores, at the front of the maps of the exits that need them
        // (taken with the final marks). Nothing is changed when the maps cannot grow.
        let taken: Vec<bool> = (0..nsnap)
            .map(|n| is_taken(buf, &marked, &guards, n, last == Some(n)))
            .collect();
        let target = |c: &Carrier| crate::ir::StoreTarget::Image(c.slot);
        let entries: Vec<Vec<SnapEntry>> = (0..nsnap)
            .map(|n| {
                kept.iter()
                    .filter(|_| taken[n])
                    .filter_map(|c| {
                        c.entry(buf, n).map(|value| {
                            SnapEntry::store(c.generator, target(c), value)
                                .with_flags(SnapEntry::SINK)
                        })
                    })
                    .collect()
            })
            .collect();
        if buf
            .prepend_snap_entries(|n| entries[n as usize].clone())
            .is_err()
        {
            return 0;
        }
    }
    for (r, tag) in refs.iter().zip(tags) {
        if let Some(ins) = buf.ins_mut(*r) {
            ins.set_regsp(tag, 0);
        }
    }
    // Entries of a sunk allocation, or of its box, name the allocation.
    let unbox: Vec<(IrRef, IrRef)> = refs
        .iter()
        .filter(|r| buf.op(**r) == IrOp::BOX)
        .map(|r| (*r, buf.ins(*r).ref1()))
        .filter(|(_, inner)| sunk_refs.contains(inner))
        .collect();
    for n in 0..nsnap as u32 {
        let entries = buf.snap_entries_mut(n);
        let mut i = 0;
        while let Some(entry) = entries.get_mut(i) {
            if entry.is_frame() {
                i += 2;
                continue;
            }
            if !entry.is_store() {
                let value = entry.value();
                let value = unbox
                    .iter()
                    .find(|(boxed, _)| *boxed == value)
                    .map_or(value, |(_, inner)| *inner);
                if sunk_refs.contains(&value) {
                    *entry = entry.with_value(value).with_flags(SnapEntry::SINK);
                }
            }
            i += 1;
        }
    }
    buf.sink_tags = true;
    sunk_refs.len()
}

#[cfg(test)]
mod tests;
