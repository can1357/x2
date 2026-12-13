//! Sunk allocations (jit-ir.md §5.6): the stores that belong to an allocation the sink pass
//! removed, and what an exit materialises for each snapshot.

use crate::ir::{Field, IrBuf, IrIns, IrOp, IrRef, IrType, RID_SINK, SnapEntry};


/// The five arguments of a `CARG` chain whose base is a constant object.
///
/// They are a string recipe's
/// rooted plan and the four arguments to `str_plan` (`VSTR`), or a function's code constant and
/// the four other arguments to `make_function` (`NEWFUNC`).
pub fn format_args(buf: &IrBuf, mut chain: IrRef) -> Option<[IrRef; 5]> {
    let mut args = [IrRef::NONE_OPERAND; 5];
    for arg in args[1..].iter_mut().rev() {
        let cell = buf.get(chain)?;
        if cell.op() != IrOp::CARG {
            return None;
        }
        *arg = cell.ref2();
        chain = cell.ref1();
    }
    args[0] = chain;
    (chain.is_const() && buf.op(chain) == IrOp::KOBJ).then_some(args)
}

/// The three arguments of a `NEWMATCH`'s `CARG` chain: the compiled payload constant, the
/// string subject and the boxed integer `lastIndex` its search started from.
pub fn match_args(buf: &IrBuf, chain: IrRef) -> Option<[IrRef; 3]> {
    let outer = buf.get(chain)?;
    let inner = buf.get(outer.ref1())?;
    if outer.op() != IrOp::CARG || inner.op() != IrOp::CARG {
        return None;
    }
    let payload = inner.ref1();
    (payload.is_const() && buf.op(payload) == IrOp::KOBJ).then_some([payload, inner.ref2(), outer.ref2()])
}

/// Decodes a `NEWDICT` recipe in insertion order. No heap objects are dereferenced:
/// a key must be a trace-rooted exact str constant and a value must be boxable.
pub fn dict_fields(buf: &IrBuf, ins: IrIns) -> Option<Vec<(IrRef, IrRef)>> {
    if ins.op() != IrOp::NEWDICT {
        return None;
    }
    let mut chain = ins.ref1();
    let mut pairs = Vec::with_capacity(usize::from(ins.op2));
    for _ in 0..ins.op2 {
        let item = buf.get(chain)?;
        let name = buf.get(item.ref1())?;
        if item.op() != IrOp::CARG || name.op() != IrOp::CARG {
            return None;
        }
        let (key, value) = (name.ref2(), item.ref2());
        if !key.is_const() || buf.get(key)?.op() != IrOp::KOBJ
            || buf.ty(key).base() != IrType::STR || !buf.get(value)?.t.is_value()
        {
            return None;
        }
        pairs.push((key, value));
        chain = name.ref1();
    }
    if chain != IrRef::NONE {
        return None;
    }
    pairs.reverse();
    Some(pairs)
}

/// Where a sunk store writes into its object.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum SunkTarget {
    /// A field (`FSTORE` through `FREF obj, field`).
    Field(Field),
    /// Item `k` of a tuple or list (`ASTORE` through `AREF` with a constant index).
    Item(i64),
    /// Instance inline value `i` (`ISTORE` through `IREF obj, i`).
    Inline(u16),
    /// An exact str key (boxed constant bits, trace-rooted) of a fixed dictionary.
    DictKey(u64),
    /// Word `w` of a live dict's `entries` buffer (`ASTORE` through `AREF (FLOAD d dict.entries) KI64 w`).
    DictWord(u16),
    /// A compact dict's inline value slot; distinct from an ordinary table's entry word.
    DictInline(u16),
}

/// One store an exit replays into a materialised object.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct SunkStore {
    /// The store instruction.
    pub store: IrRef,
    /// Where it writes.
    pub target: SunkTarget,
    /// The stored value (boxed by its IR type for `Value` memory, raw for raw fields).
    pub value: IrRef,
}

/// An object an exit materialises: the allocation and its sunk stores in instruction order.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SunkObject {
    /// The allocation instruction.
    pub alloc: IrRef,
    /// The allocation opcode, used to choose its exit constructor.
    pub op: IrOp,
    /// The allocation's IR type (`tuple`, `list`, `obj`).
    pub ty: IrType,
    /// `NEWOBJ`, `NEWBIGINT`, `NEWCELL`, `NEWTYPED`, `NEWSTRJOIN`: the type constant (`KOBJ`);
    /// `NEWITER`: the sequence (which may itself be a sunk allocation); `NEWSTR`: its constant
    /// contents; `NEWFUNC`: its argument chain (the
    /// code constant, spec, parent and window, [`format_args`]); otherwise ref 0.
    pub class: IrRef,
    /// Items (`NEWTUPLE`, `NEWLIST`), inline slots (`NEWOBJ`) or the iterator kind
    /// (`NEWITER`: 0 list, 1 tuple, 2 range); `NEWTYPED` and `NEWSTRJOIN`: the storage recipe.
    pub count: u16,
    /// The stores to replay, in instruction order.
    pub stores: Vec<SunkStore>,
}

/// The allocation a store writes into at a constant location, with the location.
///
/// Recognised (LuaJIT `sink_checkalloc`), each inside the allocation's shape so that replaying
/// it onto the object the constructor makes is exact: `FSTORE` through `FREF alloc` into an
/// instance (a list's length, capacity and buffer are its constructor's) or into the
/// `int.low`/`int.high` payload words of a `NEWBIGINT`, `ISTORE` through
/// `IREF alloc i` of a `NEWOBJ` (below its inline count an overwrite of a slot bound to
/// `None`; at or above it an append, which the recorder emits only behind its `used == i <
/// limit` guard, so appends are contiguous and within the class's inline capacity; exits
/// replay inline stores in index order before the `hdr.aux` stores), `ASTORE` through `AREF`
/// of `FREF alloc tuple.item0` (a tuple) or `FLOAD alloc list.items` (a list) with a constant
/// `i64` index below the item count. Any other store into an allocation makes it escape.
pub fn store_target(buf: &IrBuf, store: IrIns) -> Option<(IrRef, SunkTarget)> {
    let address = buf.ins(store.ref1());
    let (owner, target) = match store.op() {
        IrOp::FSTORE if address.op() == IrOp::FREF => (
            address.ref1(),
            SunkTarget::Field(Field::from_u16(address.op2)?),
        ),
        IrOp::ISTORE if address.op() == IrOp::IREF => {
            (address.ref1(), SunkTarget::Inline(address.op2))
        }
        IrOp::ASTORE if address.op() == IrOp::AREF => {
            let index = address.ref2();
            if buf.op(index) != IrOp::KI64 {
                return None;
            }
            let base = buf.ins(address.ref1());
            if base.op() == IrOp::FREF && base.op2 == Field::DictInlineValues as u16 {
                let owner = base.ref1();
                let alloc = buf.get(owner)?;
                let word = u16::try_from(buf.payload(index)).ok()?;
                return (alloc.op() == IrOp::NEWCOMPACTDICT && word < alloc.op2)
                    .then_some((owner, SunkTarget::DictInline(word)));
            }
            let items_of = match (base.op(), Field::from_u16(base.op2)) {
                (IrOp::FREF, Some(Field::TupleItem0)) | (IrOp::FLOAD, Some(Field::ListItems)) => {
                    base.ref1()
                }
                _ => return None,
            };
            (items_of, SunkTarget::Item(buf.payload(index) as i64))
        }
        _ => return None,
    };
    let alloc = buf.get(owner).filter(|_| !owner.is_const())?;
    let fits = match (alloc.op(), target) {
        (IrOp::NEWTUPLE, SunkTarget::Item(k)) => {
            buf.op(address.ref1()) == IrOp::FREF && (0..i64::from(alloc.op1)).contains(&k)
        }
        (IrOp::NEWLIST, SunkTarget::Item(k)) => {
            buf.op(address.ref1()) == IrOp::FLOAD && (0..i64::from(alloc.op1)).contains(&k)
        }
        (IrOp::NEWOBJ, SunkTarget::Inline(_) | SunkTarget::Field(_)) => true,
        (IrOp::NEWCELL, SunkTarget::Field(Field::CellContents)) => true,
        (IrOp::NEWTYPED, SunkTarget::Field(field)) => field.typed_view_init(),
        (IrOp::NEWSTRJOIN, SunkTarget::Field(field)) => {
            (objects::string::inline_join_variable(alloc.op2) && matches!(field, Field::StrLength | Field::StrState))
                || field.str_join_word().is_some_and(|word|
                    objects::string::inline_join_layout(alloc.op2).is_some_and(|(_, _, n)| word < n))
        }
        (IrOp::NEWBIGINT, SunkTarget::Field(field)) => {
            matches!(field, Field::IntLow | Field::IntHigh | Field::HdrAux)
        }
        (IrOp::NEWITER, SunkTarget::Field(field)) => {
            if alloc.op2 == crate::ir::ops::NEWITER_RANGE {
                matches!(field, Field::RangeItCurrent | Field::RangeItRemaining)
            } else {
                matches!(field, Field::SeqItIndex | Field::SeqItSequence)
            }
        }
        _ => false,
    };
    fits.then_some((owner, target))
}

/// Pre-indexed sunk stores grouped by allocation in ascending instruction order, so
/// [`sunk_objects_indexed`] avoids rescanning the buffer per snapshot.
#[derive(Default)]
pub struct SunkIndex {
    entries: Vec<(IrRef, SunkStore)>,
}

impl SunkIndex {
    /// Records a sunk store for `owner`; calls must be in ascending `store.store` order.
    pub fn push(&mut self, owner: IrRef, store: SunkStore) {
        self.entries.push((owner, store));
    }

    /// Sorts the recorded stores by owner while preserving ascending `store.store` order
    /// within each owner.
    pub fn finish(&mut self) {
        self.entries.sort_by_key(|&(owner, _)| owner);
    }

    /// Sunk stores of `alloc` strictly before `limit`, in ascending instruction order.
    fn stores_before(&self, alloc: IrRef, limit: IrRef) -> &[(IrRef, SunkStore)] {
        let start = self.entries.partition_point(|&(owner, _)| owner < alloc);
        let rest = &self.entries[start..];
        let end = rest.partition_point(|&(owner, s)| owner == alloc && s.store < limit);
        &rest[..end]
    }
}

/// The object an exit at a snapshot covering instructions from `limit` materialises for the
/// sunk allocation `alloc`: its sunk stores between the allocation and `limit`.
pub fn sunk_object(buf: &IrBuf, alloc: IrRef, limit: IrRef) -> Option<SunkObject> {
    sunk_object_with(buf, alloc, limit, None)
}

fn sunk_object_with(
    buf: &IrBuf,
    alloc: IrRef,
    limit: IrRef,
    index: Option<&SunkIndex>,
) -> Option<SunkObject> {
    let ins = buf.get(alloc)?;
    let op = ins.op();
    if !buf.sink_tags || ins.r() != RID_SINK {
        return None;
    }
    if !op.is_sinkable() {
        // A fused region's output (jit-ir.md §2.1): made again from the region's inputs.
        crate::opt::bigfuse::output_load(buf, alloc)?;
        return Some(SunkObject { alloc, op, ty: ins.t.base(), class: IrRef::NONE_OPERAND, count: 0, stores: Vec::new() });
    }
    let (class, count) = match op {
        IrOp::NEWOBJ | IrOp::NEWITER | IrOp::NEWSTR | IrOp::NEWCOMPACTDICT => (ins.ref1(), ins.op2),
        IrOp::NEWBIGINT | IrOp::NEWCELL => (ins.ref1(), 0),
        IrOp::NEWTYPED | IrOp::NEWSTRJOIN => (ins.ref1(), ins.op2),
        IrOp::NEWDICT => (IrRef::NONE_OPERAND, ins.op2),
        IrOp::VSTR | IrOp::NEWMATCH => (IrRef::NONE_OPERAND, 0),
        IrOp::NEWMETHOD | IrOp::NEWFUNC => (ins.ref1(), 0),
        _ => (IrRef::NONE_OPERAND, ins.op1),
    };
    let mut stores = Vec::new();
    // Replay __self__ as a store after every shell exists: the receiver can itself
    // be virtual, and its fields may point back to this very method.
    if op == IrOp::NEWMETHOD {
        stores.push(SunkStore {
            store: alloc,
            target: SunkTarget::Field(Field::MethodSelf),
            value: ins.ref2(),
        });
    }
    if let Some(index) = index {
        for &(_, s) in index.stores_before(alloc, limit) {
            if s.store > alloc {
                stores.push(s);
            }
        }
    } else {
        let mut r = IrRef(alloc.0 + 1);
        while r < limit && r < buf.nins() {
            let store = buf.ins(r);
            if store.r() == RID_SINK
                && let Some((owner, target)) = store_target(buf, store)
                && owner == alloc
            {
                stores.push(SunkStore {
                    store: r,
                    target,
                    value: store.ref2(),
                });
            }
            r = IrRef(r.0 + 1);
        }
    }
    Some(SunkObject {
        alloc,
        op,
        ty: ins.t.base(),
        class,
        count,
        stores,
    })
}

/// Whether an exit through a snapshot with map `entries` allocates while restoring.
///
/// That takes a sunk
/// object to materialise or a wide int (`i64`) slot entry to box (frame and generator data
/// words and deferred stores skipped).
pub fn exit_allocates(buf: &IrBuf, entries: &[SnapEntry]) -> bool {
    for entry in crate::ir::snap::values(entries) {
        // A deferred store writes its value raw or as stored (never boxed wide: §5.10); one of
        // a sunk value (a generator image store, §11.4) materialises it.
        if entry.is_sink()
            || (!entry.is_store() && !entry.is_i32() && buf.ty(entry.value()).base() == IrType::I64)
        {
            return true;
        }
    }
    false
}

/// The generator and slot of an image store (`ASTORE` through `AREF (FREF g gen.image) KI64
/// k`), if `store` is one.
pub fn image_slot(buf: &IrBuf, store: IrIns) -> Option<(IrRef, u16)> {
    if store.op() != IrOp::ASTORE {
        return None;
    }
    let address = buf.ins(store.ref1());
    if address.op() != IrOp::AREF || buf.op(address.ref2()) != IrOp::KI64 {
        return None;
    }
    let image = buf.ins(address.ref1());
    if image.op() != IrOp::FREF || image.op2 != Field::GenImage as u16 {
        return None;
    }
    let slot = u16::try_from(buf.payload(address.ref2())).ok()?;
    Some((image.ref1(), slot))
}

/// Classify constant-offset dictionary stores by their addressing mode. A shape-guarded
/// receiver never carries a pointer to its own slots.
pub fn dict_store(buf: &IrBuf, store: IrIns) -> Option<(IrRef, super::StoreTarget)> {
    if store.op() != IrOp::ASTORE {
        return None;
    }
    let address = buf.ins(store.ref1());
    if address.op() != IrOp::AREF || buf.op(address.ref2()) != IrOp::KI64 {
        return None;
    }
    let entries = buf.ins(address.ref1());
    let word = u16::try_from(buf.payload(address.ref2())).ok()?;
    let target = match (entries.op(), Field::from_u16(entries.op2)) {
        (IrOp::FLOAD, Some(Field::DictEntries)) => super::StoreTarget::DictWord(word),
        (IrOp::FREF, Some(Field::DictInlineValues)) => super::StoreTarget::DictInline(word),
        _ => return None,
    };
    Some((entries.ref1(), target))
}

/// True when `r` is an allocation the sink pass removed (`r = RID_SINK`).
pub fn is_sunk(buf: &IrBuf, r: IrRef) -> bool {
    buf.sink_tags
        && !r.is_const()
        && buf
            .get(r)
            .is_some_and(|ins| {
                ins.r() == RID_SINK
                    && (ins.op().is_sinkable()
                        || (ins.op() == IrOp::XLOAD && crate::opt::bigfuse::output_load(buf, r).is_some()))
            })
}

/// The objects an exit through snapshot `snapno` materialises, once each.
///
/// Those are the ones of its `SINK`
/// entries in map order, then the sunk allocations reachable from them through stored values
/// (and a `NEWITER`'s sequence), breadth first. Every object is allocated before any store is
/// replayed, so stores may refer to any of them, cycles included (jit-ir.md §5.6).
pub fn sunk_objects(buf: &IrBuf, snapno: u32) -> Vec<SunkObject> {
    sunk_objects_with(buf, snapno, None)
}

/// Like [`sunk_objects`], looking up sunk stores in a pre-built [`SunkIndex`].
pub fn sunk_objects_indexed(buf: &IrBuf, snapno: u32, index: &SunkIndex) -> Vec<SunkObject> {
    sunk_objects_with(buf, snapno, Some(index))
}

fn sunk_objects_with(buf: &IrBuf, snapno: u32, index: Option<&SunkIndex>) -> Vec<SunkObject> {
    let Some(snap) = buf.snaps().get(snapno as usize) else {
        return Vec::new();
    };
    let mut out: Vec<SunkObject> = Vec::new();
    let mut queue = std::collections::VecDeque::new();
    for entry in buf.snap_values(snapno) {
        if entry.is_sink() {
            queue.push_back(entry.value());
        }
    }
    while let Some(alloc) = queue.pop_front() {
        if out.iter().any(|object| object.alloc == alloc) {
            continue;
        }
        if let Some(object) = sunk_object_with(buf, alloc, snap.ins, index) {
            let nested = object
                .stores
                .iter()
                .map(|store| store.value)
                .chain((object.op == IrOp::NEWITER).then_some(object.class))
                .filter(|&value| is_sunk(buf, value));
            queue.extend(nested);
            out.push(object);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{RID_NONE, SnapEntry};

    #[test]
    fn store_targets() {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let k1 = buf.ki64(1).expect("room");
        let v = buf.kint(7).expect("room");
        let tuple = buf
            .emit(IrOp::NEWTUPLE, IrType::TUPLE.guarded(), 2, 0)
            .expect("room");
        let base = buf
            .emit(IrOp::FREF, IrType::PTR, tuple.0, Field::TupleItem0 as u16)
            .expect("room");
        let aref = buf
            .emit(IrOp::AREF, IrType::PTR, base.0, k1.0)
            .expect("room");
        let store = buf
            .emit(IrOp::ASTORE, IrType::NIL, aref.0, v.0)
            .expect("room");
        assert_eq!(
            store_target(&buf, buf.ins(store)),
            Some((tuple, SunkTarget::Item(1)))
        );
        let index = buf.emit(IrOp::SLOAD, IrType::VAL, 1, 0).expect("room");
        let varref = buf
            .emit(IrOp::AREF, IrType::PTR, base.0, index.0)
            .expect("room");
        let varstore = buf
            .emit(IrOp::ASTORE, IrType::NIL, varref.0, v.0)
            .expect("room");
        assert_eq!(store_target(&buf, buf.ins(varstore)), None);
        // Outside the allocation's shape: an item past the count, a list's length.
        let k2 = buf.ki64(2).expect("room");
        let past = buf
            .emit(IrOp::AREF, IrType::PTR, base.0, k2.0)
            .expect("room");
        let past = buf
            .emit(IrOp::ASTORE, IrType::NIL, past.0, v.0)
            .expect("room");
        assert_eq!(store_target(&buf, buf.ins(past)), None);
        let list = buf
            .emit(IrOp::NEWLIST, IrType::LIST.guarded(), 2, 0)
            .expect("room");
        let len = buf
            .emit(IrOp::FREF, IrType::PTR, list.0, Field::ListLen as u16)
            .expect("room");
        let len = buf
            .emit(IrOp::FSTORE, IrType::NIL, len.0, k2.0)
            .expect("room");
        assert_eq!(store_target(&buf, buf.ins(len)), None);
        let items = buf
            .emit(IrOp::FLOAD, IrType::PTR, list.0, Field::ListItems as u16)
            .expect("room");
        let item = buf
            .emit(IrOp::AREF, IrType::PTR, items.0, k1.0)
            .expect("room");
        let item = buf
            .emit(IrOp::ASTORE, IrType::NIL, item.0, v.0)
            .expect("room");
        assert_eq!(
            store_target(&buf, buf.ins(item)),
            Some((list, SunkTarget::Item(1)))
        );
    }

    #[test]
    fn sunk_objects_collect_stores_before_the_snapshot() {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let k0 = buf.ki64(0).expect("room");
        let v = buf.kint(7).expect("room");
        let w = buf.kint(8).expect("room");
        let tuple = buf
            .emit(IrOp::NEWTUPLE, IrType::TUPLE.guarded(), 1, 0)
            .expect("room");
        let base = buf
            .emit(IrOp::FREF, IrType::PTR, tuple.0, Field::TupleItem0 as u16)
            .expect("room");
        let aref = buf
            .emit(IrOp::AREF, IrType::PTR, base.0, k0.0)
            .expect("room");
        let first = buf
            .emit(IrOp::ASTORE, IrType::NIL, aref.0, v.0)
            .expect("room");
        let snap = buf
            .snapshot(0, 1, 0, 0, &[SnapEntry::new(0, tuple, SnapEntry::SINK)])
            .expect("room");
        let later = buf
            .emit(IrOp::ASTORE, IrType::NIL, aref.0, w.0)
            .expect("room");
        buf.sink_tags = true;
        for r in buf.inst_refs() {
            let sunk = r == tuple || r == first || r == later;
            buf.ins_mut(r)
                .expect("ins")
                .set_regsp(if sunk { RID_SINK } else { RID_NONE }, 0);
        }
        let objects = sunk_objects(&buf, snap);
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0].op, IrOp::NEWTUPLE);
        assert_eq!(objects[0].count, 1);
        assert_eq!(
            objects[0].stores,
            vec![SunkStore {
                store: first,
                target: SunkTarget::Item(0),
                value: v,
            }]
        );
    }
}
