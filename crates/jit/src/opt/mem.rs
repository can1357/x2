//! Memory optimisation (LuaJIT `lj_opt_mem.c`, jit-study.md §1.6).
//!
//! The module provides alias analysis of the IR's memory operations, store-to-load forwarding, redundant-load elimination across stores and
//! calls that cannot write the location, and dead-store elimination. [`Mem`] is the
//! [`MemOpt`] hook the FOLD pipeline calls for every load and store it would otherwise CSE or
//! append.
//!
//! # Locations
//!
//! A load or store addresses one [`Loc`]: a field (`FLOAD obj f`, `FSTORE (FREF obj f)`), an
//! item of a list buffer or a tuple's inline items (`ALOAD`/`ASTORE` through `AREF base i`), an
//! instance inline value (`ILOAD`/`ISTORE` through `IREF obj i`) or raw memory (`XLOAD`,
//! `XSTORE`). Two locations of different kinds never alias except raw memory, which may alias
//! everything. Fields alias only with the same field id (objects never have two layouts),
//! inline values only with the same index; then the objects decide ([`obj_alias`]): the same
//! ref must alias; different exact heap kinds, different object constants, two different
//! allocations, an allocation and anything defined before it, or an allocation that has not
//! escaped and anything defined after it cannot alias. Items disambiguate by their base (two
//! bases loaded from objects that cannot alias, or a list buffer and a tuple's items) and
//! their index (different constants, or `x + k1` and `x + k2` with `k1 != k2`).
//!
//! # What kills a load
//!
//! A load's value stays valid until an aliasing store or a call that may write it
//! ([`Life`]): mutable memory dies at `CALLS` and `CALLG`; version fields (`type.version`,
//! `dict.keys_version`, the function's fields) and `XLOAD_READONLY` memory die at the same
//! calls, since helpers that store (a dict insertion, an attribute assignment) change versions
//! without running Python; the immutable tuple fields and items and `rangeit.step` never die;
//! the thread's fields die at every call and allocation (the trace publishes `th.pc`/`th.base`
//! there); `th.poll`, `hdr.gc` and volatile `XLOAD`s are never forwarded. `CALLN`, `CALLL`,
//! `CALLA` and allocations write no memory a trace can read.
//!
//! # Dead stores
//!
//! A store of the value an aliasing earlier store already wrote, with no conflicting store and
//! no `CALLS`/`CALLG` between, is dropped. A store that overwrites an earlier store to the
//! same location removes the earlier one when nothing between could observe it: no guard (an
//! exit reads memory), no load that may alias, no call that may read memory, and no `LOOP`.
//!
//! Write barriers (`OBAR`) are eliminated by FOLD and CSE (`opt::fold`): an `OBAR` on an
//! allocation with no collection point since, or after an earlier `OBAR` on the same owner with
//! no collection point between (docs/contracts/gc.md (b)).

use super::{MemOpt, StoreAction};
use crate::ir::field::FieldKind;
use crate::ir::ops::{XLOAD_READONLY, XLOAD_VALUE, XLOAD_VOLATILE, XLOAD_WIDTH};
use crate::ir::sunk::is_alloc;
use crate::ir::{CallInfo, Effects, Field, IrBuf, IrError, IrIns, IrOp, IrRef, IrType};

/// The result of comparing two memory references.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Alias {
    /// They cannot address the same memory.
    No,
    /// They may.
    May,
    /// They do.
    Must,
}

/// The memory one load or store addresses.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Loc {
    /// Field `field` of object `obj` (`REF_TH` for the thread's fields).
    Field {
        /// The object.
        obj: IrRef,
        /// The field.
        field: Field,
    },
    /// An item through `AREF base index`.
    Item {
        /// The `AREF`.
        aref: IrRef,
        /// The item array's address.
        base: IrRef,
        /// The index (`i64`).
        index: IrRef,
    },
    /// Instance inline value `index` through `IREF obj index`.
    Inline {
        /// The `IREF`.
        iref: IrRef,
        /// The instance.
        obj: IrRef,
        /// The inline index.
        index: u16,
    },
    /// Raw memory at `ptr`.
    Raw {
        /// The address.
        ptr: IrRef,
        /// Bytes accessed.
        width: u32,
    },
}

impl Loc {
    /// The latest definition the address depends on: no load or store of this location lies
    /// before it (an item's `AREF` may be re-emitted later than its base and index).
    pub const fn anchor(self) -> IrRef {
        match self {
            Self::Field { obj, .. } | Self::Inline { obj, .. } => obj,
            Self::Item { base, index, .. } => {
                if base.0 > index.0 {
                    base
                } else {
                    index
                }
            }
            Self::Raw { ptr, .. } => ptr,
        }
    }
}

/// How long a loaded value stays valid (module docs).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Life {
    /// Never reused.
    Volatile,
    /// Never changes after initialisation.
    Immutable,
    /// Changed only by helpers that store or run Python.
    Version,
    /// A thread field: changed by every call and allocation.
    Thread,
    /// Ordinary mutable memory.
    Mutable,
}

/// The location `ins` loads (`FLOAD`, `ALOAD`, `ILOAD`, `XLOAD`).
pub fn load_loc(buf: &IrBuf, ins: IrIns) -> Option<Loc> {
    match ins.op() {
        IrOp::FLOAD => Some(Loc::Field {
            obj: ins.ref1(),
            field: Field::from_u16(ins.op2)?,
        }),
        IrOp::ALOAD => item_loc(buf, ins.ref1()),
        IrOp::ILOAD => inline_loc(buf, ins.ref1()),
        IrOp::XLOAD => Some(Loc::Raw {
            ptr: ins.ref1(),
            width: 1 << (ins.op2 & XLOAD_WIDTH),
        }),
        _ => None,
    }
}

/// The location `ins` stores to (`FSTORE`, `ASTORE`, `ISTORE`, `XSTORE`).
pub fn store_loc(buf: &IrBuf, ins: IrIns) -> Option<Loc> {
    match ins.op() {
        IrOp::FSTORE => {
            let fref = buf.ins(ins.ref1());
            if fref.op() != IrOp::FREF {
                return None;
            }
            Some(Loc::Field {
                obj: fref.ref1(),
                field: Field::from_u16(fref.op2)?,
            })
        }
        IrOp::ASTORE => item_loc(buf, ins.ref1()),
        IrOp::ISTORE => inline_loc(buf, ins.ref1()),
        IrOp::XSTORE => {
            let t = buf.ty(ins.ref2());
            Some(Loc::Raw {
                ptr: ins.ref1(),
                width: if t.is_value() { 8 } else { t.width() },
            })
        }
        _ => None,
    }
}

/// The item location of `AREF` `aref`.
fn item_loc(buf: &IrBuf, aref: IrRef) -> Option<Loc> {
    let ins = buf.ins(aref);
    (ins.op() == IrOp::AREF).then_some(Loc::Item {
        aref,
        base: ins.ref1(),
        index: ins.ref2(),
    })
}

/// The inline-value location of `IREF` `iref`.
fn inline_loc(buf: &IrBuf, iref: IrRef) -> Option<Loc> {
    let ins = buf.ins(iref);
    (ins.op() == IrOp::IREF).then_some(Loc::Inline {
        iref,
        obj: ins.ref1(),
        index: ins.op2,
    })
}

/// The kind of an item array.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Items {
    /// A tuple's inline items (immutable).
    Tuple,
    /// A list's item buffer.
    List,
    /// A generator's inline slot image.
    GenImage,
    /// A dict's entry array (`FLOAD dict.entries`; keys and values as `Value` words).
    DictEntries,
}

/// The kind and owner of an item array address: `FREF obj tuple.item0`, `FLOAD obj
/// list.items`, `FREF obj gen.image` or `FLOAD obj dict.entries`. Arrays of different kinds
/// never overlap.
fn items_owner(buf: &IrBuf, base: IrRef) -> Option<(Items, IrRef)> {
    let ins = buf.ins(base);
    match (ins.op(), Field::from_u16(ins.op2)) {
        (IrOp::FREF, Some(Field::TupleItem0)) => Some((Items::Tuple, ins.ref1())),
        (IrOp::FLOAD, Some(Field::ListItems)) => Some((Items::List, ins.ref1())),
        (IrOp::FREF, Some(Field::GenImage)) => Some((Items::GenImage, ins.ref1())),
        (IrOp::FLOAD, Some(Field::DictEntries)) => Some((Items::DictEntries, ins.ref1())),
        _ => None,
    }
}

/// How long the value loaded by `ins` from `loc` stays valid.
pub fn lifetime(buf: &IrBuf, ins: IrIns, loc: Loc) -> Life {
    match loc {
        Loc::Field { field, .. } => match field {
            Field::ThPoll | Field::HdrGc => Life::Volatile,
            Field::TupleLen
            | Field::TupleItem0
            | Field::RangeItStep
            | Field::MethodFunc
            | Field::MethodSelf
            | Field::GenFunc
            | Field::StrLength
            | Field::StrData => Life::Immutable,
            // `str.hash` is cached lazily by hashing helpers: a load before caching sees -1;
            // `str.state` gains its interned bit when the str is interned (the width bits
            // never change).
            Field::TypeVersion
            | Field::DictKeysVersion
            | Field::StrHash
            | Field::StrState
            | Field::FuncKbase
            | Field::FuncEntry
            | Field::FuncCode
            | Field::FuncVersion
            | Field::FuncFastArity
            | Field::FuncGlobals
            | Field::FuncBuiltins
            | Field::FuncDefaults
            | Field::FuncKwdefaults
            | Field::FuncClosure
            | Field::ThStackEnd
            | Field::ThRecursionLimit => Life::Version,
            field if field.is_thread() => Life::Thread,
            _ => Life::Mutable,
        },
        Loc::Item { base, .. } => match items_owner(buf, base) {
            Some((Items::Tuple, _)) => Life::Immutable,
            _ => Life::Mutable,
        },
        Loc::Inline { .. } => Life::Mutable,
        Loc::Raw { .. } => {
            if ins.op() == IrOp::XLOAD && ins.op2 & XLOAD_VOLATILE != 0 {
                Life::Volatile
            } else if ins.op() == IrOp::XLOAD && ins.op2 & XLOAD_READONLY != 0 {
                Life::Version
            } else {
                Life::Mutable
            }
        }
    }
}

/// Whether two object references address the same object.
pub fn obj_alias(buf: &IrBuf, a: IrRef, b: IrRef) -> Alias {
    if a == b {
        return Alias::Must;
    }
    let (ta, tb) = (buf.ty(a).base(), buf.ty(b).base());
    if ta.is_heap() && tb.is_heap() && ta != tb {
        return Alias::No;
    }
    let (ka, kb) = (buf.op(a) == IrOp::KOBJ, buf.op(b) == IrOp::KOBJ);
    if ka && kb {
        return if buf.payload(a) == buf.payload(b) {
            Alias::Must
        } else {
            Alias::No
        };
    }
    match (is_alloc(buf.op(a)), is_alloc(buf.op(b))) {
        (true, true) => Alias::No,
        (true, false) => fresh_alias(buf, a, b),
        (false, true) => fresh_alias(buf, b, a),
        (false, false) => Alias::May,
    }
}

/// An allocation against another reference: an object that existed before the allocation is
/// a different one; a reference defined after it is the allocation only if it escaped.
fn fresh_alias(buf: &IrBuf, alloc: IrRef, other: IrRef) -> Alias {
    if other < alloc || !escaped(buf, alloc, other) {
        Alias::No
    } else {
        Alias::May
    }
}

/// Whether allocation `alloc` may have become reachable from memory or the frame before
/// `until`: any use except address computations, loads through them, identity compares and
/// write barriers, and any `CALLG` (it writes the snapshot back into the frame).
fn escaped(buf: &IrBuf, alloc: IrRef, until: IrRef) -> bool {
    let mut r = IrRef(alloc.0 + 1);
    while r < until && r < buf.nins() {
        let ins = buf.ins(r);
        let op = ins.op();
        if op == IrOp::CALLG {
            return true;
        }
        let info = op.info();
        let uses = (info.op1 == crate::ir::Operand::Ref && ins.op1 == alloc.0)
            || (info.op2 == crate::ir::Operand::Ref && ins.op2 == alloc.0);
        let harmless = matches!(
            op,
            IrOp::FREF | IrOp::IREF | IrOp::FLOAD | IrOp::OBAR | IrOp::ABAR | IrOp::EQ | IrOp::NE
        );
        if uses && !harmless {
            return true;
        }
        r = IrRef(r.0 + 1);
    }
    false
}

/// Whether two item array bases address the same array.
fn base_alias(buf: &IrBuf, a: IrRef, b: IrRef) -> Alias {
    if a == b {
        return Alias::Must;
    }
    match (items_owner(buf, a), items_owner(buf, b)) {
        (Some((ta, oa)), Some((tb, ob))) => {
            if ta != tb || obj_alias(buf, oa, ob) == Alias::No {
                Alias::No
            } else {
                Alias::May
            }
        }
        _ => Alias::May,
    }
}

/// The constant value of an `i64` index, if constant.
fn index_const(buf: &IrBuf, r: IrRef) -> Option<i64> {
    (buf.op(r) == IrOp::KI64).then(|| buf.payload(r) as i64)
}

/// `(base, offset)` of an index: `x + k` gives `(x, k)`, anything else `(index, 0)`.
fn index_parts(buf: &IrBuf, r: IrRef) -> (IrRef, i64) {
    let ins = buf.ins(r);
    if ins.op() == IrOp::ADD
        && ins.t.base() == IrType::I64
        && let Some(k) = index_const(buf, ins.ref2())
    {
        (ins.ref1(), k)
    } else {
        (r, 0)
    }
}

/// Whether two indices are the same.
fn index_alias(buf: &IrBuf, a: IrRef, b: IrRef) -> Alias {
    if a == b {
        return Alias::Must;
    }
    if let (Some(x), Some(y)) = (index_const(buf, a), index_const(buf, b)) {
        return if x == y { Alias::Must } else { Alias::No };
    }
    let ((xa, ka), (xb, kb)) = (index_parts(buf, a), index_parts(buf, b));
    if xa == xb {
        if ka == kb { Alias::Must } else { Alias::No }
    } else {
        Alias::May
    }
}

/// Whether two locations overlap.
pub fn alias(buf: &IrBuf, a: Loc, b: Loc) -> Alias {
    match (a, b) {
        (Loc::Field { obj: oa, field: fa }, Loc::Field { obj: ob, field: fb }) => {
            if fa == fb {
                obj_alias(buf, oa, ob)
            } else {
                Alias::No
            }
        }
        (
            Loc::Item {
                aref: ra,
                base: ba,
                index: ia,
            },
            Loc::Item {
                aref: rb,
                base: bb,
                index: ib,
            },
        ) => {
            if ra == rb {
                return Alias::Must;
            }
            match (base_alias(buf, ba, bb), index_alias(buf, ia, ib)) {
                (Alias::No, _) | (_, Alias::No) => Alias::No,
                (Alias::Must, Alias::Must) => Alias::Must,
                _ => Alias::May,
            }
        }
        (
            Loc::Inline {
                obj: oa, index: ia, ..
            },
            Loc::Inline {
                obj: ob, index: ib, ..
            },
        ) => {
            if ia == ib {
                obj_alias(buf, oa, ob)
            } else {
                Alias::No
            }
        }
        (Loc::Raw { ptr: pa, width: wa }, Loc::Raw { ptr: pb, width: wb }) => {
            if pa == pb {
                return if wa == wb { Alias::Must } else { Alias::May };
            }
            if buf.op(pa) == IrOp::KPTR && buf.op(pb) == IrOp::KPTR {
                let (xa, xb) = (buf.payload(pa), buf.payload(pb));
                let disjoint =
                    xa.wrapping_add(u64::from(wa)) <= xb || xb.wrapping_add(u64::from(wb)) <= xa;
                return if disjoint { Alias::No } else { Alias::May };
            }
            Alias::May
        }
        (Loc::Raw { .. }, _) | (_, Loc::Raw { .. }) => Alias::May,
        _ => Alias::No,
    }
}

/// True when `op` is a store.
const fn is_store(op: IrOp) -> bool {
    matches!(
        op,
        IrOp::FSTORE | IrOp::ASTORE | IrOp::ISTORE | IrOp::XSTORE
    )
}

/// True when `op` is a call or an allocation.
const fn is_call_point(op: IrOp) -> bool {
    matches!(
        op,
        IrOp::CALLN
            | IrOp::CALLL
            | IrOp::CALLA
            | IrOp::CALLS
            | IrOp::CALLG
            | IrOp::NEWTUPLE
            | IrOp::NEWLIST
            | IrOp::NEWOBJ
            | IrOp::NEWITER
            | IrOp::NEWSTR
    )
}

/// The memory optimiser: the [`MemOpt`] hook over a call table.
#[derive(Clone, Copy, Debug)]
pub struct Mem {
    /// The call table `CALL*` instructions index.
    calls: &'static [CallInfo],
}

impl Mem {
    /// A memory optimiser for traces calling helpers of `calls` (unknown ids are treated as
    /// writing everything).
    pub const fn new(calls: &'static [CallInfo]) -> Self {
        Self { calls }
    }
}

impl MemOpt for Mem {
    fn load(&mut self, buf: &mut IrBuf, ins: IrIns) -> Result<Option<IrRef>, IrError> {
        forward_load(buf, self.calls, ins)
    }

    fn store(&mut self, buf: &mut IrBuf, ins: IrIns) -> Result<StoreAction, IrError> {
        eliminate_store(buf, self.calls, ins)
    }
}

/// The effects of helper `id` (all of them when unknown).
fn effects(calls: &[CallInfo], id: u16) -> Effects {
    calls.get(id as usize).map_or(
        Effects::ALLOC
            .with(Effects::RAISE)
            .with(Effects::PYTHON)
            .with(Effects::STORE)
            .with(Effects::LOAD),
        |info| info.effects,
    )
}

/// Whether the call or allocation `ins` ends the validity of a load with lifetime `life`.
fn kills(calls: &[CallInfo], life: Life, ins: IrIns) -> bool {
    let op = ins.op();
    match life {
        Life::Volatile => true,
        Life::Immutable => false,
        Life::Thread => is_call_point(op),
        Life::Version | Life::Mutable => match op {
            IrOp::CALLG => true,
            IrOp::CALLS => {
                let e = effects(calls, ins.op2);
                e.contains(Effects::STORE) || e.contains(Effects::PYTHON)
            }
            _ => false,
        },
    }
}

/// True when a load of `ins` reads a `Value` (boxing applies between a store and the load).
fn reads_value(ins: IrIns, loc: Loc) -> bool {
    match loc {
        Loc::Field { field, .. } => field.kind() == FieldKind::Val,
        Loc::Item { .. } | Loc::Inline { .. } => true,
        Loc::Raw { .. } => ins.op2 & XLOAD_VALUE != 0,
    }
}

/// The load `ins` given that its memory holds `value` (a stored value or an earlier load of
/// the same location): `value` itself when the types agree, a `BOX` or a (guarded) `UNBOX` of
/// it between `val` and a typed `Value` load, `None` when the types cannot agree.
fn adapt(
    buf: &mut IrBuf,
    ins: IrIns,
    value_memory: bool,
    value: IrRef,
) -> Result<Option<IrRef>, IrError> {
    let (tl, tv) = (ins.t.base(), buf.ty(value).base());
    if tl == tv {
        return Ok(Some(value));
    }
    if !value_memory {
        return Ok(None);
    }
    if tl == IrType::VAL && tv.is_value() {
        return buf.cse(IrOp::BOX, IrType::VAL, value.0, 0).map(Some);
    }
    if tv == IrType::VAL && tl.is_value() {
        return buf.cse(IrOp::UNBOX, ins.t, value.0, 0).map(Some);
    }
    Ok(None)
}

/// The value of the load `ins` known from an earlier access to the same location, or `None`.
///
/// The earlier store or load must have nothing between it and `ins` that may write the location
/// (LuaJIT `fwd_ahload`/`lj_opt_fwd_fload`). May append a `BOX`/`UNBOX` that converts between boxed and typed views of the value. Does
/// nothing in register mode.
pub fn forward_load(
    buf: &mut IrBuf,
    calls: &[CallInfo],
    ins: IrIns,
) -> Result<Option<IrRef>, IrError> {
    if buf.regsp_mode() {
        return Ok(None);
    }
    let Some(loc) = load_loc(buf, ins) else {
        return Ok(None);
    };
    let life = lifetime(buf, ins, loc);
    if life == Life::Volatile {
        return Ok(None);
    }
    let value_memory = reads_value(ins, loc);
    let floor = loc.anchor().max(IrRef::TH);
    let mut r = buf.nins();
    while r.0 > floor.0 + 1 {
        r = IrRef(r.0 - 1);
        let other = buf.ins(r);
        let op = other.op();
        if is_store(op) {
            match store_loc(buf, other).map(|stored| alias(buf, loc, stored)) {
                Some(Alias::No) => {}
                Some(Alias::Must) => {
                    if loc_same_width(buf, ins, other) {
                        return adapt(buf, ins, value_memory, other.ref2());
                    }
                    return Ok(None);
                }
                _ => return Ok(None),
            }
        } else if op == ins.op() && other.op1 == ins.op1 && other.op2 == ins.op2 {
            return adapt(buf, ins, value_memory, r);
        } else if is_call_point(op) && kills(calls, life, other) {
            return Ok(None);
        }
    }
    // Nothing since the allocation changed the length: it is the allocated count.
    match loc {
        Loc::Field {
            obj,
            field: Field::TupleLen | Field::ListLen,
        } if obj == floor && matches!(buf.op(obj), IrOp::NEWTUPLE | IrOp::NEWLIST) => {
            let count = buf.ins(obj).op1;
            let k = buf.ki64(i64::from(count))?;
            adapt(buf, ins, value_memory, k)
        }
        // A fresh instance's type is its class (`alloc_object`'s header).
        Loc::Field {
            obj,
            field: Field::HdrType,
        } if obj == floor
            && buf.op(obj) == IrOp::NEWOBJ
            && buf.op(buf.ins(obj).ref1()) == IrOp::KOBJ =>
        {
            let class = buf.payload(buf.ins(obj).ref1());
            let k = buf.kptr(class)?;
            adapt(buf, ins, value_memory, k)
        }
        // A fresh instance's inline slots below its count are bound to `None`; any other
        // index read before a store is a trailing field, which `finish_object` sets to
        // `UNBOUND` (an inline slot at or above `used` is read only behind a `used` guard).
        Loc::Inline { obj, index, .. } if obj == floor && buf.op(obj) == IrOp::NEWOBJ => {
            let value = if index < buf.ins(obj).op2 {
                abi::Value::NONE
            } else {
                abi::Value::UNBOUND
            };
            let k = buf.kval(value.to_bits())?;
            adapt(buf, ins, value_memory, k)
        }
        // A fresh iterator holds its sequence at index 0.
        Loc::Field {
            obj,
            field: Field::SeqItSequence,
        } if obj == floor && buf.op(obj) == IrOp::NEWITER => {
            adapt(buf, ins, value_memory, buf.ins(obj).ref1())
        }
        Loc::Field {
            obj,
            field: Field::SeqItIndex,
        } if obj == floor && buf.op(obj) == IrOp::NEWITER => {
            let k = buf.ki64(0)?;
            adapt(buf, ins, value_memory, k)
        }
        _ => Ok(None),
    }
}

/// For raw memory: whether the store writes exactly the bytes the load reads.
fn loc_same_width(buf: &IrBuf, load: IrIns, store: IrIns) -> bool {
    if load.op() != IrOp::XLOAD {
        return true;
    }
    let width = 1_u32 << (load.op2 & XLOAD_WIDTH);
    let t = buf.ty(store.ref2());
    let stored = if t.is_value() { 8 } else { t.width() };
    width == stored && ((load.op2 & XLOAD_VALUE != 0) == t.is_value())
}

/// True when `t` never holds a heap reference: `None`/bools, ints, floats and raw scalars.
const fn immediate_type(t: IrType) -> bool {
    let t = t.base();
    (t.0 >= IrType::NONE.0 && t.0 <= IrType::FLT.0) || (t.is_raw() && t.0 != IrType::PTR.0)
}

/// True when the store value `r` is never a heap reference, even after boxing.
pub(crate) fn immediate_value(buf: &IrBuf, r: IrRef) -> bool {
    let r = if buf.op(r) == IrOp::BOX && !buf.ty(r).is_phi() {
        buf.ins(r).ref1()
    } else {
        r
    };
    immediate_type(buf.ty(r))
        || (buf.op(r) == IrOp::KVAL && !abi::Value::from_bits(buf.payload(r)).is_heap())
}

/// The object owning the memory a store writes (the owner of an item buffer), if known.
fn store_owner(buf: &IrBuf, store: IrIns) -> Option<IrRef> {
    match store_loc(buf, store)? {
        Loc::Field { obj, .. } | Loc::Inline { obj, .. } => Some(obj),
        Loc::Item { base, .. } => items_owner(buf, base).map(|(_, owner)| owner),
        Loc::Raw { .. } => None,
    }
}

/// Whether a write barrier `OBAR obj` appended now is needed (docs/contracts/gc.md (b): only a
/// store of a heap reference needs one).
///
/// Scans back to the last collection point (allocation, `CALLA`/`CALLS`/`CALLG`, `LOOP`) or the
/// last `OBAR obj`, whichever is later: the barrier is needed when a store in between may
/// write a heap reference into `obj` (its owner is unknown or may alias `obj`). Barriers
/// follow their stores (jit-ir.md §10). In register mode it answers true.
pub fn barrier_needed(buf: &IrBuf, obj: IrRef) -> bool {
    if buf.regsp_mode() {
        return true;
    }
    let mut r = buf.nins();
    while r.0 > IrRef::TH.0 + 1 {
        r = IrRef(r.0 - 1);
        let ins = buf.ins(r);
        let op = ins.op();
        let collects = matches!(
            op,
            IrOp::NEWTUPLE
                | IrOp::NEWLIST
                | IrOp::NEWOBJ
                | IrOp::NEWITER
                | IrOp::NEWSTR
                | IrOp::CALLA
                | IrOp::CALLS
                | IrOp::CALLG
                | IrOp::LOOP
        );
        if collects {
            return false;
        }
        if op == IrOp::OBAR && ins.ref1() == obj {
            return false;
        }
        if is_store(op)
            && !immediate_value(buf, ins.ref2())
            && store_owner(buf, ins).is_none_or(|owner| obj_alias(buf, owner, obj) != Alias::No)
        {
            return true;
        }
    }
    false
}

/// Whether the store `ins` is appended (LuaJIT `lj_opt_dse_ahstore`/`lj_opt_dse_fstore`).
///
/// It is dropped when an aliasing earlier store already wrote the same value; an earlier store to the
/// same location that nothing could observe becomes a `NOP`. Does nothing in register mode.
pub fn eliminate_store(
    buf: &mut IrBuf,
    calls: &[CallInfo],
    ins: IrIns,
) -> Result<StoreAction, IrError> {
    if buf.regsp_mode() {
        return Ok(StoreAction::Emit);
    }
    let Some(loc) = store_loc(buf, ins) else {
        return Ok(StoreAction::Emit);
    };
    let value = ins.op2;
    let floor = loc.anchor().max(IrRef::TH);
    let mut r = buf.nins();
    while r.0 > floor.0 + 1 {
        r = IrRef(r.0 - 1);
        let other = buf.ins(r);
        let op = other.op();
        if is_store(op) {
            let Some(stored) = store_loc(buf, other) else {
                return Ok(StoreAction::Emit);
            };
            match alias(buf, loc, stored) {
                Alias::No => {}
                Alias::May => {
                    if other.op2 != value {
                        return Ok(StoreAction::Emit);
                    }
                }
                Alias::Must => {
                    if other.op2 == value && op == ins.op() {
                        return Ok(StoreAction::Drop);
                    }
                    if op == ins.op() && unobserved(buf, loc, r) {
                        buf.nop(r);
                    }
                    return Ok(StoreAction::Emit);
                }
            }
        } else if matches!(op, IrOp::CALLS | IrOp::CALLG) && kills(calls, Life::Mutable, other) {
            return Ok(StoreAction::Emit);
        }
    }
    Ok(StoreAction::Emit)
}

/// Whether nothing after the store at `store` can observe the memory at `loc` it wrote: no
/// guard, no `LOOP`, no load that may alias, no call that may read memory (every call but a
/// pure `CALLN`).
fn unobserved(buf: &IrBuf, loc: Loc, store: IrRef) -> bool {
    let mut r = IrRef(store.0 + 1);
    while r < buf.nins() {
        let ins = buf.ins(r);
        let op = ins.op();
        if ins.t.is_guard() || op == IrOp::LOOP || op == IrOp::CALLG {
            return false;
        }
        if matches!(op, IrOp::CALLL | IrOp::CALLA | IrOp::CALLS) {
            return false;
        }
        if let Some(read) = load_loc(buf, ins)
            && alias(buf, loc, read) != Alias::No
        {
            return false;
        }
        r = IrRef(r.0 + 1);
    }
    true
}

#[cfg(test)]
mod tests;
