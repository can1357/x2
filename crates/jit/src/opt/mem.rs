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
//! everything but heap memory when its region is known ([`Region`]: a frame slot at `BASE`
//! plus a constant, or a summing sink's state on the native stack; neither overlaps a field,
//! an inline value, an item of a known heap array or the other region; a dict's storage
//! buffer, addressed from `dict.entries` or `dict.indices`, likewise, except that it holds
//! the items of dict entries; an `ArrayBuffer`'s bytes, addressed from `backing.data`, lie
//! outside the collected heap and overlap only raw memory not inside a heap object, and no
//! item, items being `Value`s). Two raw addresses
//! that are one base plus different constants are disjoint when their bytes do not overlap.
//! Elements of two typed-array views are disjoint after a guard that the views' byte spans do
//! not overlap ([`views_apart`]) with no `CALLS`/`CALLG` since: views of one buffer may
//! overlap, so only that guard, never the views being two refs, tells them apart.
//! Fields alias only with the same field id (objects never have two layouts), inline values
//! only with the same index; then the objects decide ([`obj_alias`]): the same
//! ref must alias; different exact heap kinds, different object constants, two different
//! allocations, an allocation and anything defined before it, or an allocation that has not
//! escaped and anything defined after it cannot alias, nor two references a guard `NE a b`
//! before the access proved different ([`alias_at`]; the recorder guards inlined generators
//! distinct). Items disambiguate by their base (two
//! bases loaded from objects that cannot alias, or a list buffer and a tuple's items) and
//! their index (different constants, or `x + k1` and `x + k2` with `k1 != k2`, including
//! immediate-int sums converted to `i64`).
//!
//! # What kills a load
//!
//! A load's value stays valid until an aliasing store or a call that may write it
//! ([`Life`]): mutable memory dies at `CALLS` and `CALLG`; version fields (`type.version`,
//! `dict.keys_version`, `dict.shape`, the function's fields, a typed array's `jsta.flags`) and
//! `XLOAD_READONLY` memory die at the same calls, since helpers that store (a dict insertion, an
//! attribute assignment, `Object.setPrototypeOf` on a view) change them without running
//! Python; the immutable tuple fields and items, `rangeit.step` and a typed array's other view
//! fields (`jsta.*`, fixed once its base constructor ran) never die;
//! the thread's fields die at every call and allocation (the trace publishes `th.pc`/`th.base`
//! there); an `XLOAD_GUEST` switch dies only where guest code runs (`CALLG`, a helper with
//! `Effects::PYTHON`) and no store writes it; `th.poll`, `hdr.gc` and volatile `XLOAD`s are
//! never forwarded. `CALLN`, `CALLL`,
//! `CALLA` and allocations write no memory a trace can read.
//!
//! A store that only may write the location does not end the search when a store that does
//! write it lies before it and both wrote the same value (two generators of one function
//! suspended at the same `YIELD` store the same resume state).
//!
//! # Dead stores
//!
//! A store of the value an aliasing earlier store already wrote, with no conflicting store and
//! no `CALLS`/`CALLG` between, is dropped. A write-back of an unchanged, losslessly loaded
//! value is dropped too, provided no collection point intervenes. A store that overwrites an
//! earlier store to the same location removes the earlier one when nothing between could observe
//! it: no guard (an exit reads memory), no load that may alias, no call that may read memory,
//! and no `LOOP`.
//!
//! Write barriers (`OBAR`) are eliminated by FOLD and CSE (`opt::fold`): an `OBAR` on an
//! allocation with no collection point since, or after an earlier `OBAR` on the same owner with
//! no collection point between (docs/contracts/gc.md (b)).

use super::{MemOpt, StoreAction};
use crate::helpers::{FEED_FLOAT_SUM, FEED_INT_SUM};
use crate::ir::field::FieldKind;
use crate::ir::ops::{UNBOX_INTS, XLOAD_GUEST, XLOAD_READONLY, XLOAD_VALUE, XLOAD_VOLATILE, XLOAD_WIDTH, conv_mode};
use crate::ir::types::int_payload;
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
    /// A runtime switch (`XLOAD_GUEST`): no IR store writes it and only guest code flips it,
    /// so it changes at `CALLG` and at helpers with `Effects::PYTHON` alone.
    Guest,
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
    /// A detached dict's table buffer (`FLOAD dict.table`): the table's metadata, then its
    /// entries (keys and values as `Value` words), so an index counts words from the table
    /// pointer, not from the first entry.
    DictTable,
    /// Values in a compact dict's inline tail. Layout changes kill cached dict memory.
    DictInline,
}

/// The kind and owner of an item array address: `FREF obj tuple.item0`, `FLOAD obj
/// list.items`, `FREF obj gen.image`, `FREF obj dict.inline_values`, `FLOAD obj dict.entries`
/// or `FLOAD obj dict.table`. Arrays of different kinds never overlap: a dict keeps the
/// storage class it was allocated with, so no buffer is an embedded table's entries for one
/// dict and a detached table for another.
fn items_owner(buf: &IrBuf, base: IrRef) -> Option<(Items, IrRef)> {
    let ins = buf.ins(base);
    match (ins.op(), Field::from_u16(ins.op2)) {
        (IrOp::FREF, Some(Field::TupleItem0)) => Some((Items::Tuple, ins.ref1())),
        (IrOp::FLOAD, Some(Field::ListItems)) => Some((Items::List, ins.ref1())),
        (IrOp::FREF, Some(Field::GenImage)) => Some((Items::GenImage, ins.ref1())),
        (IrOp::FLOAD, Some(Field::DictEntries)) => Some((Items::DictEntries, ins.ref1())),
        (IrOp::FLOAD, Some(Field::DictTable)) => Some((Items::DictTable, ins.ref1())),
        (IrOp::FREF, Some(Field::DictInlineValues)) => Some((Items::DictInline, ins.ref1())),
        _ => None,
    }
}

/// Whether one of the item arrays at `a` and `b` is a detached dict's table and the other
/// has no known owner: the latter may be that table's entries reached through a raw load
/// of its entries pointer, indexed from the first entry where the table is indexed from
/// its pointer, so equal or different indices decide nothing.
fn index_origins_differ(buf: &IrBuf, a: IrRef, b: IrRef) -> bool {
    let table = |base| matches!(items_owner(buf, base), Some((Items::DictTable, _)));
    (table(a) && items_owner(buf, b).is_none()) || (table(b) && items_owner(buf, a).is_none())
}

/// Whether `a` and `b` are `dict.table` and another name of the word it reads: an embedded
/// table's `dict.used` or a compact dict's `dict.literal_owner`. A dict has one of the three
/// storages at a time, but the refs do not say which, so a store through either name ends
/// what is known of the table pointer.
const fn names_table_word(a: Field, b: Field) -> bool {
    matches!(
        (a, b),
        (Field::DictTable, Field::DictUsed | Field::DictLiteralOwner)
            | (Field::DictUsed | Field::DictLiteralOwner, Field::DictTable)
    )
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
            | Field::SliceStart
            | Field::SliceStop
            | Field::SliceStep
            | Field::GenFunc
            | Field::StrLength
            | Field::StrData
            | Field::FrozenKeyFilter
            | Field::JsTaByteOffset
            | Field::JsTaLength
            | Field::JsTaByteEnd => Life::Immutable,
            // `str.hash` is cached lazily by hashing helpers: a load before caching sees -1;
            // `str.state` gains its interned bit when the str is interned (the width bits
            // never change). A typed array's flags gain `VIEW_PROTOTYPE` when
            // `Object.setPrototypeOf` replaces its prototype.
            Field::JsTaFlags
            | Field::TypeVersion
            | Field::DictKeysVersion
            | Field::DictShape
            | Field::StrHash
            | Field::StrState
            | Field::StrUtf16Back
            | Field::FuncKbase
            | Field::CodeEntry
            | Field::FuncCode
            | Field::NativeDef
            | Field::FuncVersion
            | Field::CodeArgcount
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
            } else if ins.op() == IrOp::XLOAD && ins.op2 & XLOAD_GUEST != 0 {
                Life::Guest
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
    obj_alias_at(buf, a, b, None)
}

/// What the alias queries of one search learned about the guards before one instruction: the
/// class facts of each object asked about ([`class_facts`]) and, for each pair of objects,
/// whether a guard told them apart ([`guarded_distinct`], [`class_distinct`]). A search for
/// an earlier access to a location compares its object with the object of every store it
/// meets, so it walks the `FLOAD` and `NE` chains once per object and pair instead of once
/// per store ([`alias_in`]). Valid while the instructions before `at` stay as they are.
#[derive(Default)]
pub struct AliasMemo {
    at: Option<IrRef>,
    facts: Vec<(IrRef, Vec<(ClassFact, IrRef, IrRef)>)>,
    apart: Vec<((IrRef, IrRef), bool)>,
}

impl AliasMemo {
    /// Forgets everything unless it was learned at `at`.
    fn at(&mut self, at: IrRef) {
        if self.at != Some(at) {
            self.at = Some(at);
            self.facts.clear();
            self.apart.clear();
        }
    }

    /// The index of `obj`'s class facts at `at` (the memo's instruction).
    fn facts_of(&mut self, buf: &IrBuf, obj: IrRef, at: IrRef) -> usize {
        if let Some(index) = self.facts.iter().position(|(known, _)| *known == obj) {
            return index;
        }
        self.facts.push((obj, class_facts(buf, obj, at)));
        self.facts.len() - 1
    }
}

/// [`obj_alias`] at instruction `at` (when given): a guard `NE a b` before `at` (the recorder
/// guards inlined generators distinct) proves the references different there.
fn obj_alias_at(buf: &IrBuf, a: IrRef, b: IrRef, at: Option<IrRef>) -> Alias {
    obj_alias_in(buf, a, b, at, None)
}

/// [`obj_alias_at`] with what `memo` (when given) learned before.
fn obj_alias_in(buf: &IrBuf, a: IrRef, b: IrRef, at: Option<IrRef>, memo: Option<&mut AliasMemo>) -> Alias {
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
    match (buf.op(a).is_sinkable(), buf.op(b).is_sinkable()) {
        (true, true) => Alias::No,
        (true, false) | (false, true) => {
            let (alloc, other) = if buf.op(a).is_sinkable() { (a, b) } else { (b, a) };
            match (fresh_alias(buf, alloc, other), at) {
                // An escaped allocation and a later reference a guard told apart.
                (Alias::May, Some(at)) if guarded_distinct(buf, a, b, at) => Alias::No,
                (alias, _) => alias,
            }
        }
        (false, false) => {
            let Some(at) = at else {
                return Alias::May;
            };
            let apart = match memo {
                None => {
                    guarded_distinct(buf, a, b, at) || {
                        let facts_a = class_facts(buf, a, at);
                        !facts_a.is_empty() && class_distinct(buf, &facts_a, &class_facts(buf, b, at))
                    }
                }
                Some(memo) => {
                    memo.at(at);
                    let key = (a.min(b), a.max(b));
                    match memo.apart.iter().find(|(pair, _)| *pair == key) {
                        Some(&(_, apart)) => apart,
                        None => {
                            let apart = guarded_distinct(buf, a, b, at) || {
                                let index_a = memo.facts_of(buf, a, at);
                                !memo.facts[index_a].1.is_empty() && {
                                    let index_b = memo.facts_of(buf, b, at);
                                    class_distinct(buf, &memo.facts[index_a].1, &memo.facts[index_b].1)
                                }
                            };
                            memo.apart.push((key, apart));
                            apart
                        }
                    }
                }
            };
            if apart { Alias::No } else { Alias::May }
        }
    }
}

/// What guards before an instruction proved about the class of an object: the class itself
/// (`EQ (FLOAD obj hdr.type) KPTR`) or its version (`EQ (FLOAD (FLOAD obj hdr.type)
/// type.version) K32`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ClassFact {
    /// The class's address.
    Class(u64),
    /// The class's version tag.
    Version(u64),
}

/// The class facts of `obj` guarded before `at`, each with the loads it rests on (the
/// `hdr.type` load and the load the guard compares).
fn class_facts(buf: &IrBuf, obj: IrRef, at: IrRef) -> Vec<(ClassFact, IrRef, IrRef)> {
    let mut facts = Vec::new();
    // One walk down the `FLOAD` chain: a version load comes after the class load it reads.
    let mut versions: Vec<(u16, IrRef)> = Vec::new();
    let mut r = buf.chain(IrOp::FLOAD).0;
    while r > obj.0 {
        let ins = buf.ins(IrRef(r));
        if r < at.0 && ins.op2 == Field::TypeVersion as u16 {
            versions.push((ins.op1, IrRef(r)));
        }
        if r < at.0 && ins.op1 == obj.0 && ins.op2 == Field::HdrType as u16 {
            let ty = IrRef(r);
            if let Some(class) = guarded_constant(buf, ty, at) {
                facts.push((ClassFact::Class(class), ty, ty));
            }
            for &(_, version) in versions.iter().filter(|(of, _)| *of == r) {
                if let Some(tag) = guarded_constant(buf, version, at) {
                    facts.push((ClassFact::Version(tag), ty, version));
                }
            }
        }
        r = ins.prev;
    }
    facts
}

/// The constant a guard `EQ x k` (either order) before `at` proved `x` equal to.
fn guarded_constant(buf: &IrBuf, x: IrRef, at: IrRef) -> Option<u64> {
    let mut r = buf.chain(IrOp::EQ).0;
    while r > x.0 {
        let ins = buf.ins(IrRef(r));
        if r < at.0 && ins.t.is_guard() {
            let other = if ins.op1 == x.0 {
                Some(ins.ref2())
            } else if ins.op2 == x.0 {
                Some(ins.ref1())
            } else {
                None
            };
            if let Some(k) = other.and_then(|k| buf.const_raw(k)) {
                return Some(k);
            }
        }
        r = ins.prev;
    }
    None
}

/// Whether the class facts of two objects ([`class_facts`] before one instruction) prove them
/// of different classes (jit-ir.md §11.1): their
/// classes, or the versions of their classes, were guarded equal to different constants, and
/// nothing between the earliest and the latest of the loads involved can change an object's
/// class or a class's version (a `CALLS`, a `CALLG`, a store to `hdr.type` or `type.version`,
/// a raw store of unknown region).
fn class_distinct(
    buf: &IrBuf,
    facts_a: &[(ClassFact, IrRef, IrRef)],
    facts_b: &[(ClassFact, IrRef, IrRef)],
) -> bool {
    facts_a.iter().any(|&(fa, type_a, load_a)| {
        facts_b.iter().any(|&(fb, type_b, load_b)| {
            let differ = match (fa, fb) {
                (ClassFact::Class(x), ClassFact::Class(y))
                | (ClassFact::Version(x), ClassFact::Version(y)) => x != y,
                _ => false,
            };
            let first = type_a.min(type_b);
            let last = load_a.max(load_b);
            differ && !class_may_change(buf, first, last)
        })
    })
}

/// Whether an instruction strictly between `first` and `last` may change the class of an object
/// or the version of a class.
fn class_may_change(buf: &IrBuf, first: IrRef, last: IrRef) -> bool {
    let between = |op: IrOp, hit: &dyn Fn(IrIns) -> bool| {
        let mut r = buf.chain(op).0;
        while r > first.0 {
            let ins = buf.ins(IrRef(r));
            if r < last.0 && hit(ins) {
                return true;
            }
            r = ins.prev;
        }
        false
    };
    between(IrOp::CALLS, &|_| true)
        || between(IrOp::CALLG, &|_| true)
        || between(IrOp::FSTORE, &|ins| {
            let fref = buf.ins(ins.ref1());
            fref.op2 == Field::HdrType as u16 || fref.op2 == Field::TypeVersion as u16
        })
        || between(IrOp::XSTORE, &|ins| {
            region(buf, raw_parts(buf, ins.ref1()).0) == Region::Unknown
        })
}

/// The typed-array view whose element raw address `ptr` addresses.
///
/// `ptr` derives through `ADD`s and `AREF`s from the view's first element, `ADD (FLOAD (FLOAD
/// v jsta.cell) backing.data) (FLOAD v jsta.byte_offset)`. The recorder adds only an element
/// index checked against `jsta.length` to it (record/js/typed.rs `element`), so the access lies
/// inside the view's bytes, `[byte_offset, byte_end)` from its buffer's data.
pub fn element_view(buf: &IrBuf, mut ptr: IrRef) -> Option<IrRef> {
    let field = |r: IrRef, field: Field| {
        let ins = buf.ins(r);
        (!r.is_const() && ins.op() == IrOp::FLOAD && ins.op2 == field as u16).then(|| ins.ref1())
    };
    for _ in 0..4 {
        if ptr.is_const() {
            return None;
        }
        let ins = buf.ins(ptr);
        if !matches!(ins.op(), IrOp::ADD | IrOp::AREF) || ins.t.base() != IrType::PTR {
            return None;
        }
        if ins.op() == IrOp::ADD
            && let Some(view) = field(ins.ref2(), Field::JsTaByteOffset)
            && field(ins.ref1(), Field::BackingData)
                .and_then(|cell| field(cell, Field::JsTaCell))
                == Some(view)
        {
            return Some(view);
        }
        ptr = ins.ref1();
    }
    None
}

// The span guards read `backing.data` as an integer: the cell's first word.
const _: () = assert!(Field::BackingData.offset() == 0);

/// `ADD (XLOAD (FLOAD view jsta.cell)) (FLOAD view field)`: the address of a view's first byte
/// (`jsta.byte_offset`) or of the byte past its last (`jsta.byte_end`), as an `i64`.
fn span_end(buf: &IrBuf, r: IrRef, view: IrRef, field: Field) -> bool {
    let loads = |r: IrRef, op: IrOp| !r.is_const() && buf.op(r) == op;
    if !loads(r, IrOp::ADD) {
        return false;
    }
    let (word, end) = (buf.ins(r).ref1(), buf.ins(r).ref2());
    let fload = |r: IrRef, field: Field| {
        loads(r, IrOp::FLOAD) && buf.ins(r).ref1() == view && buf.ins(r).op2 == field as u16
    };
    loads(word, IrOp::XLOAD)
        && buf.ty(word).base() == IrType::I64
        && fload(buf.ins(word).ref1(), Field::JsTaCell)
        && fload(end, field)
}

/// The guard [`views_apart`] emits for two views, before `at`: `GE (MAX first_a first_b) (MIN
/// end_a end_b)` over their byte spans ([`span_end`]), with no `CALLS`/`CALLG` anywhere after
/// it. Spans move only at calls (a resize, transfer or detach), and the trace reloads the
/// backing data after a call.
fn spans_apart(buf: &IrBuf, a: IrRef, b: IrRef, at: IrRef) -> bool {
    let calls = buf.chain(IrOp::CALLS).max(buf.chain(IrOp::CALLG));
    let pair = |r: IrRef, op: IrOp, field: Field| {
        if r.is_const() || buf.op(r) != op {
            return false;
        }
        let (x, y) = (buf.ins(r).ref1(), buf.ins(r).ref2());
        (span_end(buf, x, a, field) && span_end(buf, y, b, field))
            || (span_end(buf, x, b, field) && span_end(buf, y, a, field))
    };
    let mut r = buf.chain(IrOp::GE).0;
    while r > calls.0 {
        let ins = buf.ins(IrRef(r));
        if r < at.0
            && ins.t.is_guard()
            && pair(ins.ref1(), IrOp::MAX, Field::JsTaByteOffset)
            && pair(ins.ref2(), IrOp::MIN, Field::JsTaByteEnd)
        {
            return true;
        }
        r = ins.prev;
    }
    false
}

/// Whether the elements at raw addresses `pa` and `pb` belong to two views whose byte spans
/// a guard before `at` proved apart ([`spans_apart`]). Views of one buffer, of overlapping
/// buffers or of one object under two refs fail that guard.
fn elements_apart(buf: &IrBuf, pa: IrRef, pb: IrRef, at: IrRef) -> bool {
    if buf.regsp_mode() {
        // (The instruction chains are gone.)
        return false;
    }
    match (element_view(buf, pa), element_view(buf, pb)) {
        (Some(a), Some(b)) => a != b && spans_apart(buf, a, b, at),
        _ => false,
    }
}

/// Guards that the byte spans of the typed-array views `a` and `b` do not overlap
/// ([`spans_apart`]), so that no element store through one writes an element of the other.
/// Before `LOOP` the caller names only views the loop does not change (no `PHI`, body value
/// the ref itself): the body's copies of the accesses it covers go through the same views.
///
/// # Errors
/// The buffer is full.
pub fn views_apart(buf: &mut IrBuf, a: IrRef, b: IrRef) -> Result<(), IrError> {
    let mut span = |view: IrRef| -> Result<(IrRef, IrRef), IrError> {
        let cell = buf.cse(IrOp::FLOAD, IrType::PTR, view.0, Field::JsTaCell as u16)?;
        // (A view's span repeats for each of its pairs: nothing between stores.)
        let data = buf.cse(IrOp::XLOAD, IrType::I64, cell.0, 3)?;
        let first = buf.cse(IrOp::FLOAD, IrType::I64, view.0, Field::JsTaByteOffset as u16)?;
        let end = buf.cse(IrOp::FLOAD, IrType::I64, view.0, Field::JsTaByteEnd as u16)?;
        let first = buf.cse(IrOp::ADD, IrType::I64, data.0, first.0)?;
        let end = buf.cse(IrOp::ADD, IrType::I64, data.0, end.0)?;
        Ok((first, end))
    };
    let (first_a, end_a) = span(a)?;
    let (first_b, end_b) = span(b)?;
    let first = buf.emit(IrOp::MAX, IrType::I64, first_a.0, first_b.0)?;
    let end = buf.emit(IrOp::MIN, IrType::I64, end_a.0, end_b.0)?;
    buf.emit(IrOp::GE, IrType::NIL.guarded(), first.0, end.0)?;
    Ok(())
}

/// Whether a guard `NE a b` (either order) lies before `at`.
fn guarded_distinct(buf: &IrBuf, a: IrRef, b: IrRef, at: IrRef) -> bool {
    let floor = a.0.max(b.0);
    let mut r = buf.chain(IrOp::NE).0;
    while r > floor {
        let ins = buf.ins(IrRef(r));
        if r < at.0
            && ins.t.is_guard()
            && ((ins.op1 == a.0 && ins.op2 == b.0) || (ins.op1 == b.0 && ins.op2 == a.0))
        {
            return true;
        }
        r = ins.prev;
    }
    false
}

/// An allocation against another reference: an object that existed before the allocation is
/// a different one; a reference defined after it is the allocation only if it escaped and
/// is not a capture of an older function ([`older_capture`]).
fn fresh_alias(buf: &IrBuf, alloc: IrRef, other: IrRef) -> Alias {
    if other < alloc || older_capture(buf, other, alloc) || !escaped(buf, alloc, other) {
        Alias::No
    } else {
        Alias::May
    }
}

/// Whether `r` is a capture read from the closure of a function that existed before the
/// allocation `alloc`: `ALOAD (AREF (FREF (FLOAD f func.closure) tuple.item0) k)` with
/// `f < alloc`. A function's closure is never replaced, its code reads only entries stored
/// before the function was made, and no store changes what an entry holds (a shared
/// environment's creation sites store the same cells before they create), so the capture
/// is older than the allocation however far the allocation has escaped since.
fn older_capture(buf: &IrBuf, r: IrRef, alloc: IrRef) -> bool {
    if r.is_const() || buf.op(r) != IrOp::ALOAD {
        return false;
    }
    let slot = buf.ins(buf.ins(r).ref1());
    if slot.op() != IrOp::AREF {
        return false;
    }
    let Some((Items::Tuple, tuple)) = items_owner(buf, slot.ref1()) else {
        return false;
    };
    let closure = buf.ins(tuple);
    if tuple.is_const() || closure.op() != IrOp::FLOAD || closure.op2 != Field::FuncClosure as u16 {
        return false;
    }
    // The function is as old as the value it was unboxed from.
    let func = closure.ref1();
    let known = if !func.is_const() && buf.op(func) == IrOp::UNBOX { buf.ins(func).ref1() } else { func };
    known < alloc
}

/// Whether allocation `alloc` may have become reachable from memory or the frame before
/// `until`: any use except address computations, loads through them, identity compares,
/// write barriers and `USE`, and any `CALLG` (it writes the snapshot back into the frame).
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
            IrOp::FREF
                | IrOp::IREF
                | IrOp::FLOAD
                | IrOp::OBAR
                | IrOp::ABAR
                | IrOp::EQ
                | IrOp::NE
                | IrOp::USE
        );
        if uses && !harmless {
            return true;
        }
        r = IrRef(r.0 + 1);
    }
    false
}

/// Whether two item array bases address the same array.
fn base_alias(buf: &IrBuf, a: IrRef, b: IrRef, at: Option<IrRef>, memo: Option<&mut AliasMemo>) -> Alias {
    if a == b {
        return Alias::Must;
    }
    match (items_owner(buf, a), items_owner(buf, b)) {
        (Some((ta, oa)), Some((tb, ob))) => {
            if ta != tb || obj_alias_in(buf, oa, ob, at, memo) == Alias::No {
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
        && !ins.t.is_phi()
        && ins.t.base() == IrType::I64
        && let Some(k) = index_const(buf, ins.ref2())
    {
        (ins.ref1(), k)
    } else {
        (r, 0)
    }
}

/// The immediate-int expression converted to an index: its base and constant payload step.
fn converted_index_parts(buf: &IrBuf, r: IrRef) -> Option<(IrRef, i64)> {
    let conv = buf.ins(r);
    if conv.op() != IrOp::CONV
        || conv.t.is_phi()
        || conv.op2 != conv_mode(IrType::INT, IrType::I64)
    {
        return None;
    }
    let src = conv.ref1();
    let add = buf.ins(src);
    if !add.t.is_phi()
        && add.t.base() == IrType::INT
        && (add.op() == IrOp::ADD || (add.op() == IrOp::ADDOV && add.t.is_guard()))
    {
        let (mut base, mut step) = (add.ref1(), add.ref2());
        if buf.op(base) == IrOp::KINT {
            std::mem::swap(&mut base, &mut step);
        }
        if buf.op(step) == IrOp::KINT
            && let Some(raw) = buf.const_raw(step)
        {
            return Some((base, int_payload(raw)));
        }
    }
    Some((src, 0))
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
        return if ka == kb { Alias::Must } else { Alias::No };
    }
    if let (Some((xa, ka)), Some((xb, kb))) =
        (converted_index_parts(buf, a), converted_index_parts(buf, b))
        && xa == xb
    {
        // ADD wraps in the 47-bit payload; ADDOV exits rather than wrapping. On the
        // continuing path, both are additions modulo 2^47. Distinct valid steps
        // remain distinct, even after AREF scales the widened payload by eight.
        return if ka == kb { Alias::Must } else { Alias::No };
    }
    Alias::May
}

/// Whether two locations overlap.
pub fn alias(buf: &IrBuf, a: Loc, b: Loc) -> Alias {
    alias_at(buf, a, b, None)
}

/// [`alias`] at instruction `at` (when given), using the identity guards before it
/// ([`obj_alias_at`]).
pub fn alias_at(buf: &IrBuf, a: Loc, b: Loc, at: Option<IrRef>) -> Alias {
    alias_in(buf, a, b, at, None)
}

/// [`alias_at`] with what `memo` (when given) learned from earlier queries at the same
/// instruction, for a search that asks many ([`AliasMemo`]).
pub fn alias_in(buf: &IrBuf, a: Loc, b: Loc, at: Option<IrRef>, memo: Option<&mut AliasMemo>) -> Alias {
    match (a, b) {
        (Loc::Field { obj: oa, field: fa }, Loc::Field { obj: ob, field: fb }) => {
            if fa == fb {
                obj_alias_in(buf, oa, ob, at, memo)
            } else if names_table_word(fa, fb) {
                // Two views of one word: never `Must`, the stored value is not the loaded one.
                match obj_alias_in(buf, oa, ob, at, memo) {
                    Alias::No => Alias::No,
                    Alias::May | Alias::Must => Alias::May,
                }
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
            match (base_alias(buf, ba, bb, at, memo), index_alias(buf, ia, ib)) {
                (Alias::No, _) => Alias::No,
                _ if index_origins_differ(buf, ba, bb) => Alias::May,
                (_, Alias::No) => Alias::No,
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
                obj_alias_in(buf, oa, ob, at, memo)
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
            let ((ba, oa), (bb, ob)) = (raw_parts(buf, pa), raw_parts(buf, pb));
            let (ra, rb) = (region(buf, ba), region(buf, bb));
            if ra != Region::Unknown && rb != Region::Unknown && ra != rb {
                return Alias::No;
            }
            // A raw address inside a named heap object, including a compact dict's embedded
            // table, cannot overlap the realm or an `ArrayBuffer`'s bytes, both outside the
            // collected heap. Leave its aliasing with other memory unchanged.
            let outside_heap = |r| matches!(r, Region::RealmRandomState | Region::ByteBuffer);
            if (outside_heap(ra) && heap_field_base(buf, bb)) || (outside_heap(rb) && heap_field_base(buf, ba)) {
                return Alias::No;
            }
            if ra == Region::ByteBuffer
                && rb == Region::ByteBuffer
                && at.is_some_and(|at| elements_apart(buf, pa, pb, at))
            {
                return Alias::No;
            }
            match (oa, ob) {
                (Some(oa), Some(ob)) if ba == bb => {
                    let (oa, ob) = (i128::from(oa), i128::from(ob));
                    if oa + i128::from(wa) <= ob || ob + i128::from(wb) <= oa {
                        Alias::No
                    } else if oa == ob && wa == wb {
                        Alias::Must
                    } else {
                        Alias::May
                    }
                }
                _ => Alias::May,
            }
        }
        (Loc::Raw { ptr, .. }, other) | (other, Loc::Raw { ptr, .. }) => {
            // Items are `Value`s, which an `ArrayBuffer`'s bytes never hold, whatever array
            // (known or reached through a raw pointer) they belong to.
            if matches!(other, Loc::Item { .. }) && region(buf, raw_parts(buf, ptr).0) == Region::ByteBuffer {
                return Alias::No;
            }
            if !heap_loc(buf, other)
                || matches!(
                    other,
                    Loc::Field {
                        field: Field::StrData,
                        ..
                    }
                )
            {
                return Alias::May;
            }
            match region(buf, raw_parts(buf, ptr).0) {
                Region::Unknown => Alias::May,
                Region::DictBuffer if holds_dict_entries(buf, other) => Alias::May,
                Region::NativePayload if matches!(other, Loc::Field { .. }) => Alias::May,
                _ => Alias::No,
            }
        }
        _ => Alias::No,
    }
}

/// The memory a raw base address points into, when known.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Region {
    /// The value stack (`BASE`): slots and header words of the trace's frames, those of
    /// inlined frames included (a running generator's frame is on the stack too, its image is
    /// not). The value stack is its own mapping (`vm::stack`).
    Frame,
    /// A summing sink's state (`FEED_FLOAT_SUM`, `FEED_INT_SUM`): a local of the native
    /// `sum()` frame on the machine stack.
    Sink,
    /// The inline bytes of a str (`FREF s str.data`, at any offset): inside the str object
    /// after its fixed fields, so no field but `str.data` itself (the first byte), no inline
    /// value, no item of a known array, no frame slot and no sink's state.
    StrData,
    /// A set's entry table (`AREF (FLOAD s set.entries) i`, read raw for the stored hashes):
    /// the set's own buffer, no field, inline value, item of another known array, frame slot,
    /// sink state or str byte. Items through the same table (an unknown owner) may overlap it.
    SetEntries,
    /// A dict's storage buffer (its entries, then its index table): an address derived from
    /// `FLOAD d dict.entries` or `FLOAD d dict.indices` (the load itself, or an `AREF` or
    /// `ADD` of it at any offset). The buffer is its own heap allocation, so no field, no
    /// inline value, no item of a known array but a dict's entries, no frame slot, no sink's
    /// state and no str bytes.
    DictBuffer,
    /// The bytes of an `ArrayBuffer` (a typed array's elements): an address derived from
    /// `FLOAD c backing.data` through `ADD`s at any offsets. The storage lies outside the
    /// collected heap (an owned Rust allocation, a Python export's buffer, wasm pages), so no
    /// field, inline value, item of a known array, frame slot, sink state, str byte, dict
    /// buffer or set table. Views of one buffer may overlap each other, and raw memory of
    /// unknown region may overlap them.
    ByteBuffer,
    /// The payload of a constant native object (`FREF k hdr.type` at any offset, `k` a
    /// `Native`'s constant: a brand table's slot count and buffer): inside an object no
    /// instance inline value and no item of a known array lives in. A field may be the
    /// object's own.
    NativePayload,
    /// The GIL-protected xorshift words named by `FREF realm realm.random_state`.
    RealmRandomState,
    /// Anything else, including the heap.
    Unknown,
}

/// The region of raw base address `base` ([`raw_parts`]).
fn region(buf: &IrBuf, base: IrRef) -> Region {
    if base == IrRef::BASE {
        return Region::Frame;
    }
    let ins = buf.ins(base);
    if realm_random_addr(buf, base) {
        return Region::RealmRandomState;
    }
    let str_data = |r: IrRef| {
        !r.is_const() && buf.op(r) == IrOp::FREF && buf.ins(r).op2 == Field::StrData as u16
    };
    let dict_buffer = |r: IrRef| {
        !r.is_const()
            && buf.op(r) == IrOp::FLOAD
            && (buf.ins(r).op2 == Field::DictEntries as u16
                || buf.ins(r).op2 == Field::DictIndices as u16)
    };
    if ins.op() == IrOp::CALLN && (ins.op2 == FEED_FLOAT_SUM.0 || ins.op2 == FEED_INT_SUM.0) {
        Region::Sink
    } else if !base.is_const()
        && ins.op() == IrOp::AREF
        && buf.op(ins.ref1()) == IrOp::FLOAD
        && buf.ins(ins.ref1()).op2 == Field::SetEntries as u16
    {
        Region::SetEntries
    } else if !base.is_const()
        && (str_data(base) || (ins.op() == IrOp::ADD && str_data(ins.ref1())))
    {
        // A variable offset is a byte index the trace checked against the length.
        Region::StrData
    } else if !base.is_const()
        && (dict_buffer(base)
            || (matches!(ins.op(), IrOp::ADD | IrOp::AREF) && dict_buffer(ins.ref1())))
    {
        // A variable offset is a bucket or an entry word the probe found inside the table.
        Region::DictBuffer
    } else if byte_buffer(buf, base) {
        // Variable offsets are a view's byte offset and a checked element index.
        Region::ByteBuffer
    } else if !base.is_const()
        && ins.op() == IrOp::FREF
        && ins.op2 == Field::HdrType as u16
        && buf.op(ins.ref1()) == IrOp::KOBJ
        && buf.const_bits(ins.ref1())
            .is_some_and(|bits| objects::Gc::<objects::native::Native>::downcast(abi::Value::from_bits(bits)).is_some())
    {
        Region::NativePayload
    } else {
        Region::Unknown
    }
}

/// Whether the pointer is one of the realm's two named, non-heap xorshift words.
pub(super) fn realm_random_addr(buf: &IrBuf, ptr: IrRef) -> bool {
    let (base, offset) = raw_parts(buf, ptr);
    if base < IrRef::FIRST || !matches!(offset, Some(0 | 8)) {
        return false;
    }
    let ins = buf.ins(base);
    ins.op() == IrOp::FREF && ins.op2 == Field::RealmRandomState as u16
}

/// Whether `base` is `FLOAD c backing.data`, or `ADD`s of it at any offsets.
fn byte_buffer(buf: &IrBuf, mut base: IrRef) -> bool {
    // A view's element address is at most `data + byte_offset + scaled index`.
    for _ in 0..4 {
        if base.is_const() {
            return false;
        }
        let ins = buf.ins(base);
        match ins.op() {
            IrOp::FLOAD => return ins.op2 == Field::BackingData as u16,
            // The registered BufferItem slot promises separate element storage. A view
            // may overlap it: that is another ByteBuffer (or a raw unknown address).
            IrOp::CALLL => return ins.op2 == crate::helpers::BUFFER_AT.0,
            IrOp::ADD | IrOp::AREF if ins.t.base() == IrType::PTR => base = ins.ref1(),
            _ => return false,
        }
    }
    false
}

/// Whether `loc` is an item of a dict's entries, which live in a dict's buffer
/// ([`Region::DictBuffer`]): the hash word of an entry is written raw, its key and value as
/// items.
fn holds_dict_entries(buf: &IrBuf, loc: Loc) -> bool {
    matches!(
        loc,
        Loc::Item { base, .. }
            if matches!(items_owner(buf, base), Some((Items::DictEntries | Items::DictTable, _)))
    )
}

/// Raw address `ptr` as a base and a constant byte offset: `ADD base k` gives `base` and the
/// value of a `KI64` `k` (`None` for another constant); any other address is its own base at
/// offset 0.
fn raw_parts(buf: &IrBuf, ptr: IrRef) -> (IrRef, Option<i64>) {
    if ptr.is_const() {
        return (ptr, Some(0));
    }
    let ins = buf.ins(ptr);
    if ins.op() == IrOp::ADD && ins.ref2().is_const() {
        let k = ins.ref2();
        let offset = (buf.op(k) == IrOp::KI64).then(|| buf.payload(k).cast_signed());
        (ins.ref1(), offset)
    } else {
        (ptr, Some(0))
    }
}

/// Whether a raw base was formed from a field of an actual GC object.
fn heap_field_base(buf: &IrBuf, base: IrRef) -> bool {
    if base.is_const() {
        return false;
    }
    let ins = buf.ins(base);
    ins.op() == IrOp::FREF && buf.ty(ins.ref1()).base().is_heap()
}

/// Whether `loc` is memory inside a heap object: a field, an inline value, or an item of a
/// known heap array (tuple items, a list buffer, a generator image, dict entries), which never
/// overlaps the value stack.
fn heap_loc(buf: &IrBuf, loc: Loc) -> bool {
    match loc {
        Loc::Field { field, .. } => field != Field::RealmRandomState,
        Loc::Inline { .. } => true,
        Loc::Item { base, .. } => items_owner(buf, base).is_some(),
        Loc::Raw { .. } => false,
    }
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

/// Whether the call or allocation `ins` ends the validity of a load with lifetime `life`;
/// `spared` names the confined store classes that cannot write the load's memory
/// ([`spared_by`]): a helper with confined stores and without `PYTHON` leaves that memory
/// alone.
fn kills(calls: &[CallInfo], life: Life, ins: IrIns, spared: Effects) -> bool {
    let op = ins.op();
    match life {
        Life::Volatile => true,
        Life::Immutable => false,
        Life::Thread => op.is_call_point(),
        Life::Guest => match op {
            IrOp::CALLG => true,
            IrOp::CALLS => effects(calls, ins.op2).contains(Effects::PYTHON),
            _ => false,
        },
        Life::Version | Life::Mutable => match op {
            IrOp::CALLG => true,
            op if op.is_atomic() => !spared.contains(Effects::STORE_BUFFER),
            IrOp::CALLS => {
                let e = effects(calls, ins.op2);
                let confined = e.0 & spared.0 != 0;
                (e.contains(Effects::STORE) && !confined) || e.contains(Effects::PYTHON)
            }
            _ => false,
        },
    }
}

/// The confined store classes whose helpers cannot write `loc`.
fn spared_by(buf: &IrBuf, loc: Loc) -> Effects {
    let mut spared = Effects::PURE;
    if !dict_memory(buf, loc) {
        spared = spared.with(Effects::STORE_DICT);
    }
    if !iterator_memory(buf, loc) {
        spared = spared.with(Effects::STORE_ITER);
    }
    if !list_memory(buf, loc) {
        spared = spared.with(Effects::STORE_LIST);
    }
    if !table_memory(buf, loc) {
        spared = spared.with(Effects::STORE_TABLE);
    }
    if !buffer_memory(buf, loc) {
        spared = spared.with(Effects::STORE_BUFFER);
    }
    spared
}

/// Whether `loc` may alias a buffer's bytes, through any view or an unknown pointer.
fn buffer_memory(buf: &IrBuf, loc: Loc) -> bool {
    match loc {
        Loc::Field { .. } | Loc::Inline { .. } => false,
        Loc::Item { base, .. } => items_owner(buf, base).is_none(),
        Loc::Raw { ptr, .. } => matches!(
            region(buf, raw_parts(buf, ptr).0),
            Region::Unknown | Region::ByteBuffer
        ),
    }
}

/// Whether `loc` may be JS collection memory (`Effects::STORE_TABLE`): a native payload the
/// IR names by no field, read raw from a table's header (raw memory of unknown region, or a
/// constant native object's payload) or as an item of an array of unknown owner.
fn table_memory(buf: &IrBuf, loc: Loc) -> bool {
    match loc {
        Loc::Field { .. } | Loc::Inline { .. } => false,
        Loc::Item { base, .. } => items_owner(buf, base).is_none(),
        Loc::Raw { ptr, .. } => matches!(
            region(buf, raw_parts(buf, ptr).0),
            Region::Unknown | Region::NativePayload
        ),
    }
}

/// Whether `loc` may be list memory: fields, items (including an unknown item buffer),
/// or raw memory of unknown region. List item pointers have no dedicated raw region.
fn list_memory(buf: &IrBuf, loc: Loc) -> bool {
    matches!(
        loc,
        Loc::Field {
            // A list's mutable header auxiliary word tracks sparse index storage.
            field: Field::ListLen | Field::ListCap | Field::ListItems | Field::HdrAux,
            ..
        }
    ) || list_item_memory(buf, loc)
}

/// Whether `LPRESENT owner index` may observe a store to `loc`: its layout fields or
/// its raw bitmap, never a typed item in a known value array.
pub(super) fn list_presence_reads(buf: &IrBuf, owner: IrRef, loc: Loc) -> bool {
    match loc {
        Loc::Field {
            obj,
            field: Field::HdrAux | Field::ListCap | Field::ListItems,
        } => obj_alias(buf, owner, obj) != Alias::No,
        Loc::Field { .. } | Loc::Inline { .. } => false,
        Loc::Item { base, .. } => items_owner(buf, base).is_none(),
        Loc::Raw { ptr, .. } => region(buf, raw_parts(buf, ptr).0) == Region::Unknown,
    }
}

/// Whether `loc` may alias list items, ignoring the list object's own fields.
fn list_item_memory(buf: &IrBuf, loc: Loc) -> bool {
    match loc {
        Loc::Field { .. } | Loc::Inline { .. } => false,
        Loc::Item { base, .. } => {
            items_owner(buf, base).is_none_or(|(kind, _)| kind == Items::List)
        }
        Loc::Raw { ptr, .. } => region(buf, raw_parts(buf, ptr).0) == Region::Unknown,
    }
}

/// Whether `loc` may be an iterator's private state (`Effects::STORE_ITER`): memory no field
/// names, so only an item of an array of unknown owner or raw memory of unknown region.
fn iterator_memory(buf: &IrBuf, loc: Loc) -> bool {
    match loc {
        Loc::Field { .. } | Loc::Inline { .. } => false,
        Loc::Item { base, .. } => items_owner(buf, base).is_none(),
        Loc::Raw { ptr, .. } => matches!(region(buf, raw_parts(buf, ptr).0), Region::Unknown),
    }
}

/// Whether `loc` may be memory a dict helper writes: a `dict.*` field, an item of a dict's
/// entries or of an array of unknown owner, or raw memory of unknown region or in a dict's
/// buffer (index tables, hash words).
fn dict_memory(buf: &IrBuf, loc: Loc) -> bool {
    match loc {
        Loc::Field { field, .. } => field.name().starts_with("dict."),
        Loc::Item { base, .. } => {
            items_owner(buf, base).is_none_or(|(kind, _)| {
                matches!(kind, Items::DictEntries | Items::DictTable | Items::DictInline)
            })
        }
        Loc::Inline { .. } => false,
        Loc::Raw { ptr, .. } => matches!(
            region(buf, raw_parts(buf, ptr).0),
            Region::Unknown | Region::DictBuffer
        ),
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
/// the same location): `value` itself when the types agree; between `val` and a typed `Value`
/// load the operand of a stored `UNBOX`/`BOX` of the wanted view, else a `BOX` or a (guarded)
/// `UNBOX` of it; `None` when the types cannot agree.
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
    // As FOLD's `box_unbox`/`unbox_box`: a stored box of a value of the loaded type is that
    // value (not through a `PHI`, which in the loop body is the previous iteration's value). In
    // loop optimisation the pre-roll value then becomes the loop-carried one: a typed `PHI`.
    let through = buf.ins(value);
    let looks_through = !value.is_const() && !buf.ty(value).is_phi();
    if tl == IrType::VAL && tv.is_value() {
        if looks_through
            && through.op() == IrOp::UNBOX
            && through.op2 != UNBOX_INTS
            && buf.ty(through.ref1()).base() == IrType::VAL
        {
            return Ok(Some(through.ref1()));
        }
        return buf.cse(IrOp::BOX, IrType::VAL, value.0, 0).map(Some);
    }
    if tv == IrType::VAL && tl.is_value() {
        if looks_through && through.op() == IrOp::BOX && buf.ty(through.ref1()).base() == tl {
            return Ok(Some(through.ref1()));
        }
        return buf.cse(IrOp::UNBOX, ins.t, value.0, 0).map(Some);
    }
    Ok(None)
}

/// The index of a str loaded from the runtime's one-character Latin-1 table
/// (`ALOAD (AREF Ktable i)` typed `str`, `IrBuf::char_table`): that str is the exact one-unit
/// compact str of code point `i`, whose length, width and unit never change.
pub(crate) fn table_char(buf: &IrBuf, r: IrRef) -> Option<IrRef> {
    let table = buf.char_table()?;
    if r.is_const() || r < IrRef::FIRST {
        return None;
    }
    let load = buf.ins(r);
    if load.op() != IrOp::ALOAD || load.t.base() != IrType::STR {
        return None;
    }
    let slot = buf.ins(load.ref1());
    (slot.op() == IrOp::AREF && buf.const_raw(slot.ref1()) == Some(table)).then(|| slot.ref2())
}

/// The most pairs [`alias_blockers`] reports for one load.
pub const MAX_BLOCKERS: usize = 16;

/// The two objects whose identity decides whether a store to `stored` writes `loc`: the same
/// inline value, field or item array kind of two different object refs.
fn decided_by_identity(buf: &IrBuf, loc: Loc, stored: Loc) -> Option<(IrRef, IrRef)> {
    let (a, b) = match (loc, stored) {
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
            let ((ta, oa), (tb, ob)) = (items_owner(buf, ba)?, items_owner(buf, bb)?);
            if ta != tb {
                return None;
            }
            (oa, ob)
        }
        _ => return None,
    };
    let plain = |r: IrRef| !r.is_const() && r > IrRef::TH && buf.ty(r).is_heap();
    (a != b && plain(a) && plain(b)).then_some((a, b))
}

/// The pairs of object refs whose identity keeps [`forward_load`] from forwarding `ins`.
///
/// `ins` is a load about to be emitted that has an earlier access to its location; each pair
/// is the load's object and the object of a store in between to the same field, inline value
/// or kind of item array. A guard `NE a b` for every pair (which `alias_at` honours) makes
/// the load forwardable. Empty when the load forwards as it is, has no earlier access, or is
/// blocked by anything else (a call, raw memory, more than [`MAX_BLOCKERS`] pairs).
pub fn alias_blockers(buf: &IrBuf, calls: &[CallInfo], ins: IrIns) -> Vec<(IrRef, IrRef)> {
    let mut pairs = Vec::new();
    if buf.regsp_mode() {
        return pairs;
    }
    let Some(loc) = load_loc(buf, ins) else {
        return pairs;
    };
    let life = lifetime(buf, ins, loc);
    if matches!(life, Life::Volatile | Life::Guest) {
        return pairs;
    }
    let spared = spared_by(buf, loc);
    let floor = loc.anchor().max(IrRef::TH);
    let now = buf.nins();
    let mut events = Events::new(buf, loc, life, ins.op(), now, floor);
    let mut memo = AliasMemo::default();
    while let Some(r) = events.next(buf) {
        let other = buf.ins(r);
        let op = other.op();
        if op == IrOp::LREV && list_item_memory(buf, loc) {
            return Vec::new();
        }
        if op.is_memory_store() {
            let Some(stored) = store_loc(buf, other) else {
                return Vec::new();
            };
            match alias_in(buf, loc, stored, Some(now), Some(&mut memo)) {
                Alias::No => {}
                Alias::Must => return pairs,
                Alias::May => {
                    let Some(pair) = decided_by_identity(buf, loc, stored) else {
                        return Vec::new();
                    };
                    if !pairs.contains(&pair) {
                        if pairs.len() == MAX_BLOCKERS {
                            return Vec::new();
                        }
                        pairs.push(pair);
                    }
                }
            }
        } else if op == ins.op() && other.op1 == ins.op1 && other.op2 == ins.op2 {
            return pairs;
        } else if (op.is_call_point() || op.is_atomic()) && kills(calls, life, other, spared) {
            return Vec::new();
        }
    }
    Vec::new()
}

// The call points: every helper call and allocation.
const CALL_POINTS: &[IrOp] = opcodes_where!(op => op.is_call_point());
// The calls that may end a version or mutable value (`kills`).
const WRITING_CALLS: &[IrOp] = &[IrOp::CALLS, IrOp::CALLG];

// A sequentially consistent access orders even an ordinary read or write of aliased bytes.
const ATOMICS: &[IrOp] = opcodes_where!(op => op.is_atomic());
/// The most opcodes a search merges: the call points, atomic accesses, four scalar stores,
/// `LREV` and the load's own opcode.
const MAX_WALKED: usize = CALL_POINTS.len() + ATOMICS.len() + 6;

/// The instructions a search for an earlier access to `loc` (a load `load` with lifetime
/// `life`) must act on, between `floor` and `start` (both exclusive), newest first.
///
/// A walk over every instruction in between acts only on stores that may write `loc`, on
/// `LREV` for list items, on call points that may end its value ([`kills`]) and on loads of
/// its opcode; everything else passes. This visits just those, merging the opcodes' chains
/// from the newest down, so a search costs the memory events it meets rather than the length
/// of the trace. Stores that cannot write `loc` whatever their address are left out: a field
/// is written only by an `FSTORE` of that field (never one the verifier holds read-only) or
/// by raw memory, an item by an `ASTORE` or raw memory, an inline value by an `ISTORE` or
/// raw memory, while raw memory may meet every store.
struct Events {
    /// The next instruction of each merged chain still above `floor`.
    heads: [u16; MAX_WALKED],
    len: usize,
    floor: u16,
}

impl Events {
    fn new(buf: &IrBuf, loc: Loc, life: Life, load: IrOp, start: IrRef, floor: IrRef) -> Self {
        let mut events = Self { heads: [0; MAX_WALKED], len: 0, floor: floor.0 };
        if start.0 <= floor.0 + 1 {
            return events;
        }
        let stores: &[IrOp] = match loc {
            _ if life == Life::Guest => &[],
            Loc::Field { obj, field } if field.readonly()
                && !(matches!(field, Field::StrLength | Field::StrState) && buf.op(obj) == IrOp::NEWSTRJOIN
                    && objects::string::inline_join_variable(buf.ins(obj).op2)) => &[IrOp::XSTORE],
            Loc::Field { .. } => &[IrOp::FSTORE, IrOp::XSTORE],
            Loc::Item { .. } => &[IrOp::ASTORE, IrOp::XSTORE],
            Loc::Inline { .. } => &[IrOp::ISTORE, IrOp::XSTORE],
            Loc::Raw { .. } if life == Life::Version => &[IrOp::XSTORE],
            Loc::Raw { .. } => &[IrOp::FSTORE, IrOp::ASTORE, IrOp::ISTORE, IrOp::XSTORE],
        };
        let calls: &[IrOp] = match life {
            Life::Immutable | Life::Volatile => &[],
            Life::Thread => CALL_POINTS,
            Life::Version | Life::Mutable | Life::Guest => WRITING_CALLS,
        };
        let lrev: &[IrOp] = if list_item_memory(buf, loc) { &[IrOp::LREV] } else { &[] };
        let atomics = if matches!(life, Life::Version | Life::Mutable) && buffer_memory(buf, loc) {
            ATOMICS
        } else {
            &[]
        };
        for &op in stores.iter().chain(calls).chain(lrev).chain(atomics) {
            if op != load {
                events.push(buf, op, start);
            }
        }
        events.push(buf, load, start);
        events
    }

    /// Adds the chain of `op` from its newest instruction below `start`.
    fn push(&mut self, buf: &IrBuf, op: IrOp, start: IrRef) {
        let mut r = buf.chain(op).0;
        while r >= start.0 {
            r = buf.ins(IrRef(r)).prev;
        }
        if r > self.floor {
            self.heads[self.len] = r;
            self.len += 1;
        }
    }

    #[inline(always)]
    fn next(&mut self, buf: &IrBuf) -> Option<IrRef> {
        let r = match self.len {
            0 => return None,
            1 => {
                let r = self.heads[0];
                let prev = buf.ins(IrRef(r)).prev;
                if prev > self.floor {
                    self.heads[0] = prev;
                } else {
                    self.len = 0;
                }
                r
            }
            2 => {
                let (h0, h1) = (self.heads[0], self.heads[1]);
                let (at, r) = if h1 >= h0 { (1, h1) } else { (0, h0) };
                let prev = buf.ins(IrRef(r)).prev;
                if prev > self.floor {
                    self.heads[at] = prev;
                } else {
                    self.len = 1;
                    if at == 0 {
                        self.heads[0] = h1;
                    }
                }
                r
            }
            len => {
                let heads = &mut self.heads[..len];
                let mut at = 0;
                let mut r = heads[0];
                for (i, &h) in heads.iter().enumerate().skip(1) {
                    if h >= r {
                        r = h;
                        at = i;
                    }
                }
                let prev = buf.ins(IrRef(r)).prev;
                if prev > self.floor {
                    heads[at] = prev;
                } else {
                    self.len = len - 1;
                    heads.swap(at, len - 1);
                }
                r
            }
        };
        Some(IrRef(r))
    }
}

/// The value of the load `ins` known from an earlier access to the same location, or `None`.
///
/// The earlier store or load must have nothing between it and `ins` that may write the location
/// (LuaJIT `fwd_ahload`/`lj_opt_fwd_fload`). Between boxed and typed views it looks through a
/// stored `BOX`/`UNBOX` or appends one. Does nothing in register mode.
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
    // A one-character str of the Latin-1 table: length 1, its unit the table index.
    if let Loc::Field { obj, field } = loc
        && let Some(index) = table_char(buf, obj)
    {
        match field {
            Field::StrLength => {
                let one = buf.ki64(1)?;
                return adapt(buf, ins, value_memory, one);
            }
            Field::StrData => {
                let unit = buf.ins(index);
                if !index.is_const()
                    && unit.op() == IrOp::CONV
                    && buf.ty(unit.ref1()).base() == IrType::U8
                {
                    return adapt(buf, ins, value_memory, unit.ref1());
                }
            }
            _ => {}
        }
    }
    let floor = loc.anchor().max(IrRef::TH);
    let now = buf.nins();
    let mut spared = None;
    // The value every store met so far that may write the location wrote: the search goes
    // on only for a store that does write it and wrote that same value (whichever of them
    // was the last, the memory holds it).
    let mut maybe: Option<IrRef> = None;
    let mut events = Events::new(buf, loc, life, ins.op(), now, floor);
    let mut memo = AliasMemo::default();
    while let Some(r) = events.next(buf) {
        let other = buf.ins(r);
        let op = other.op();
        if op == IrOp::LREV && list_item_memory(buf, loc) {
            return Ok(None);
        }
        if op.is_memory_store() {
            let stored = store_loc(buf, other);
            match stored.map(|stored| alias_in(buf, loc, stored, Some(now), Some(&mut memo))) {
                Some(Alias::No) => {}
                Some(Alias::Must) => {
                    if loc_same_width(buf, ins, other)
                        && maybe.is_none_or(|value| value == other.ref2())
                    {
                        return adapt(buf, ins, value_memory, other.ref2());
                    }
                    return Ok(None);
                }
                // (Raw memory may overlap in part: only whole heap words and fields.)
                Some(Alias::May)
                    if !matches!(loc, Loc::Raw { .. })
                        && !matches!(stored, Some(Loc::Raw { .. }))
                        && maybe.is_none_or(|value| value == other.ref2()) =>
                {
                    maybe = Some(other.ref2());
                }
                _ => return Ok(None),
            }
        } else if op == ins.op() && other.op1 == ins.op1 && other.op2 == ins.op2 {
            if maybe.is_some() {
                return Ok(None);
            }
            let value = adapt(buf, ins, value_memory, r)?;
            // A raw load of the same bytes as another type (`u32` and `f32` element views)
            // gives nothing to forward but writes nothing either: look further.
            if value.is_some() || value_memory {
                return Ok(value);
            }
        } else if (op.is_call_point() || op.is_atomic())
            && kills(calls, life, other, *spared.get_or_insert_with(|| spared_by(buf, loc)))
        {
            return Ok(None);
        }
    }
    if maybe.is_some() {
        return Ok(None);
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
        Loc::Field { obj, field: Field::DictShape }
            if obj == floor && buf.op(obj) == IrOp::NEWCOMPACTDICT =>
        {
            let Some(shape) = buf.allocation_shape(buf.ins(obj).ref1()) else {
                return Ok(None);
            };
            let k = buf.k32(IrType::U16, shape)?;
            adapt(buf, ins, value_memory, k)
        }
        Loc::Field { obj, field: Field::HdrAux } if obj == floor && buf.op(obj) == IrOp::NEWOBJ => {
            let new = buf.ins(obj);
            let Some(aux) = buf.allocation_shape(new.ref1()) else {
                return Ok(None);
            };
            let aux = buf.k32(IrType::U32, objects::instance::aux_with_used(aux, u32::from(new.op2)))?;
            adapt(buf, ins, value_memory, aux)
        }
        // NEWLIST publishes every initial slot. A density guard on a still-fresh list
        // must not force its allocation to escape.
        Loc::Field {
            obj,
            field: Field::HdrAux,
        } if obj == floor && buf.op(obj) == IrOp::NEWLIST => {
            let dense = buf.k32(IrType::U32, 0)?;
            adapt(buf, ins, value_memory, dense)
        }
        // A fresh heap integer holds its value inline (`aux` 0); its payload is 0 until the
        // stores right after the allocation.
        Loc::Field {
            obj,
            field: Field::HdrAux,
        } if obj == floor && buf.op(obj) == IrOp::NEWBIGINT => {
            let inline = buf.k32(IrType::U32, 0)?;
            adapt(buf, ins, value_memory, inline)
        }
        Loc::Field {
            obj,
            field: Field::IntLow | Field::IntHigh,
        } if obj == floor && buf.op(obj) == IrOp::NEWBIGINT => {
            let zero = buf.ki64(0)?;
            adapt(buf, ins, value_memory, zero)
        }
        // A fresh inline list's capacity equals its initial count. Larger lists may have
        // been overallocated by the helper.
        Loc::Field {
            obj,
            field: Field::ListCap,
        } if obj == floor && buf.op(obj) == IrOp::NEWLIST => {
            let count = buf.ins(obj).op1;
            if objects::list::fresh_layout(usize::from(count)).is_none() {
                return Ok(None);
            }
            let k = buf.ki64(i64::from(count))?;
            adapt(buf, ins, value_memory, k)
        }
        Loc::Field { obj, field: Field::CellContents }
            if obj == floor && buf.op(obj) == IrOp::NEWCELL =>
        {
            let empty = buf.kval(abi::Value::UNBOUND.to_bits())?;
            adapt(buf, ins, value_memory, empty)
        }
        // A fresh instance's type is its class (`alloc_object`'s header).
        Loc::Field {
            obj,
            field: Field::HdrType,
        } if obj == floor
            && matches!(buf.op(obj), IrOp::NEWOBJ | IrOp::NEWBIGINT | IrOp::NEWCELL | IrOp::NEWTYPED | IrOp::NEWSTRJOIN)
            && buf.op(buf.ins(obj).ref1()) == IrOp::KOBJ =>
        {
            let class = buf.payload(buf.ins(obj).ref1());
            let k = buf.kptr(class)?;
            adapt(buf, ins, value_memory, k)
        }
        Loc::Field { obj, field: Field::StrLength | Field::StrUtf16Back }
            if obj == floor && buf.op(obj) == IrOp::NEWSTRJOIN =>
        {
            let k = if matches!(loc, Loc::Field { field: Field::StrLength, .. }) {
                let spec = buf.ins(obj).op2;
                if objects::string::inline_join_variable(spec) {
                    return Ok(None);
                }
                buf.ki64(i64::from(spec & 0xFF))?
            } else {
                buf.k32(IrType::U32, 0)?
            };
            adapt(buf, ins, value_memory, k)
        }
        Loc::Field {
            obj, field: Field::JsTaLength | Field::JsTaByteOffset | Field::JsTaByteEnd,
        } if obj == floor && buf.op(obj) == IrOp::NEWTYPED => {
            let spec = buf.ins(obj).op2;
            let count = i64::from(spec as u8);
            let kind = vm::js_runtime::buffers::ElemKind::from_tag((spec >> 8) as u8)
                .expect("verified typed-array kind");
            let value = match loc {
                Loc::Field { field: Field::JsTaLength, .. } => count,
                Loc::Field { field: Field::JsTaByteEnd, .. } => count << kind.shift(),
                _ => 0,
            };
            let k = buf.ki64(value)?;
            adapt(buf, ins, value_memory, k)
        }
        Loc::Field { obj, field: Field::JsTaFlags }
            if obj == floor && buf.op(obj) == IrOp::NEWTYPED =>
        {
            let k = buf.k32(IrType::U8, 0)?;
            adapt(buf, ins, value_memory, k)
        }
        Loc::Field { obj, field: Field::JsTaBuffer | Field::JsTaExpandos }
            if obj == floor && buf.op(obj) == IrOp::NEWTYPED =>
        {
            let k = buf.kval(abi::Value::UNDEFINED.to_bits())?;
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
        // A fresh sequence iterator's type is the list or tuple iterator class of its kind.
        Loc::Field {
            obj,
            field: Field::HdrType,
        } if obj == floor && buf.op(obj) == IrOp::NEWITER => {
            let Some(class) = buf.iter_class(buf.ins(obj).op2) else {
                return Ok(None);
            };
            let k = buf.kptr(class)?;
            adapt(buf, ins, value_memory, k)
        }
        // A fresh range iterator steps by 1 (`objects::range::exhausted_iter`; the field is
        // never stored).
        Loc::Field {
            obj,
            field: Field::RangeItStep,
        } if obj == floor
            && buf.op(obj) == IrOp::NEWITER
            && buf.ins(obj).op2 == crate::ir::ops::NEWITER_RANGE =>
        {
            let k = buf.kint(1)?;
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
        // A fresh function (`make_function`) runs its code constant with its parent's globals
        // and builtins, which nothing since the allocation changed.
        Loc::Field { obj, field } if obj == floor && buf.op(obj) == IrOp::NEWFUNC => {
            let Some([code, _, parent, _, _]) =
                crate::ir::sunk::format_args(buf, buf.ins(obj).ref1())
            else {
                return Ok(None);
            };
            match field {
                Field::FuncCode => {
                    let k = buf.kptr(buf.payload(code))?;
                    adapt(buf, ins, value_memory, k)
                }
                Field::FuncGlobals | Field::FuncBuiltins
                    if buf.ty(parent).base() == IrType::FUNC =>
                {
                    let from_parent = buf.cse(IrOp::FLOAD, IrType::VAL, parent.0, field as u16)?;
                    adapt(buf, ins, value_memory, from_parent)
                }
                // A function made for prepared code is linked: its `KBASE` is the
                // code's, which stays (`vm::function::fill`).
                Field::FuncKbase => {
                    let Some(code) = buf.const_bits(code)
                        .and_then(|bits| objects::Gc::<vm::code::Code>::downcast(abi::Value::from_bits(bits)))
                        .filter(|code| code.is_prepared() && !code.kbase().is_null())
                    else {
                        return Ok(None);
                    };
                    let k = buf.kptr(code.kbase().addr() as u64)?;
                    adapt(buf, ins, value_memory, k)
                }
                _ => Ok(None),
            }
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
    width == stored && ((load.op2 & XLOAD_VALUE != 0) == t.is_value()
        || (load.t.base() == IrType::FLT && t.base() == IrType::FLT))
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
/// write a heap reference into `obj` (its owner is unknown or may alias `obj`, identity guards
/// before the barrier included, [`obj_alias_at`]). Barriers follow their stores (jit-ir.md
/// §10). In register mode it answers true.
pub fn barrier_needed(buf: &IrBuf, obj: IrRef) -> bool {
    if buf.regsp_mode() {
        return true;
    }
    let now = buf.nins();
    let mut r = now;
    while r.0 > IrRef::TH.0 + 1 {
        r = IrRef(r.0 - 1);
        let ins = buf.ins(r);
        let op = ins.op();
        if op.may_collect() || op == IrOp::LOOP {
            return false;
        }
        if op == IrOp::OBAR && ins.ref1() == obj {
            return false;
        }
        if op == IrOp::LREV {
            return true;
        }
        if op.is_memory_store()
            && !immediate_value(buf, ins.ref2())
            && store_owner(buf, ins)
                .is_none_or(|owner| obj_alias_at(buf, owner, obj, Some(now)) != Alias::No)
        {
            return true;
        }
    }
    false
}

/// An earlier load whose bits the store would write back unchanged.
fn write_back_life(buf: &IrBuf, ins: IrIns, loc: Loc, now: IrRef) -> Option<Life> {
    let value = ins.ref2();
    if value.is_const() || buf.ty(ins.ref1()).is_phi() {
        return None;
    }
    let load = buf.ins(value);
    if load.t.is_phi() || load.op().store_of() != Some(ins.op()) || buf.ty(load.ref1()).is_phi() {
        return None;
    }
    let read = load_loc(buf, load)?;
    let t = load.t.base();
    // Loads keep every bit, a float's NaN payload included (jit-ir.md §2): a `Value` float is
    // canonical, so its boxed store writes the same word, and a raw `flt` store writes the
    // binary64 bits a raw `flt` load read.
    let lossless = if reads_value(load, read) {
        t.is_value()
    } else {
        // A narrow typed view can discard bits of a wider raw load.
        (t.is_raw() || t == IrType::FLT)
            && match read {
                Loc::Field { field, .. } => t.width() == field.kind().width(),
                Loc::Raw { width, .. } => t.width() == width,
                _ => false,
            }
    };
    if !lossless || alias_at(buf, loc, read, Some(now)) != Alias::Must {
        return None;
    }
    let life = lifetime(buf, load, read);
    (life != Life::Volatile).then_some(life)
}

/// Whether the store `ins` is appended (LuaJIT `lj_opt_dse_ahstore`/`lj_opt_dse_fstore`).
///
/// It is dropped when an earlier store already wrote the same value, or when it writes back
/// an unchanged load. An earlier store to the same location that nothing could observe
/// becomes a `NOP`. Does nothing in register mode.
pub fn eliminate_store(
    buf: &mut IrBuf,
    calls: &[CallInfo],
    ins: IrIns,
) -> Result<StoreAction, IrError> {
    // Atomic memory is disjoint from ordinary IR memory and its writes may be observed
    // by other threads, even when overwritten without an intervening read on this trace.
    if buf.regsp_mode() || ins.op() == IrOp::XASTORE {
        return Ok(StoreAction::Emit);
    }
    let Some(loc) = store_loc(buf, ins) else {
        return Ok(StoreAction::Emit);
    };
    if let Loc::Field {
        obj,
        field: Field::HdrAux,
    } = loc
        && coalesce_newobj_aux(buf, obj, ins.ref2())
    {
        return Ok(StoreAction::Drop);
    }
    let value = ins.op2;
    // A helper with confined stores leaves memory outside that region as the earlier
    // store wrote it (a generator's resume state across a `dict_set`).
    let spared = spared_by(buf, loc);
    let floor = loc.anchor().max(IrRef::TH);
    let now = buf.nins();
    let mut write_back = write_back_life(buf, ins, loc, now);
    let mut memo = AliasMemo::default();
    // (A read-only field's own stores, an allocation's initialisation, are no events.)
    if write_back.is_none() && !matches!(loc, Loc::Field { field, .. } if field.readonly()) {
        // Only stores that may write the location, `LREV` for list items and the calls that
        // may write it matter: visit just those ([`Events`]).
        let mut events = Events::new(buf, loc, Life::Mutable, ins.op(), now, floor);
        while let Some(r) = events.next(buf) {
            let other = buf.ins(r);
            let op = other.op();
            if op == IrOp::LREV {
                return Ok(StoreAction::Emit);
            }
            if op.is_memory_store() {
                let Some(stored) = store_loc(buf, other) else {
                    return Ok(StoreAction::Emit);
                };
                match alias_in(buf, loc, stored, Some(now), Some(&mut memo)) {
                    Alias::No => {}
                    Alias::May => {
                        if other.op2 != value {
                            return Ok(StoreAction::Emit);
                        }
                    }
                    Alias::Must => return Ok(earlier_store(buf, ins, loc, r, other, value)),
                }
            } else if kills(calls, Life::Mutable, other, spared) {
                return Ok(StoreAction::Emit);
            }
        }
        return Ok(StoreAction::Emit);
    }
    let mut r = now;
    while r.0 > floor.0 + 1 {
        r = IrRef(r.0 - 1);
        let other = buf.ins(r);
        let op = other.op();
        if let Some(life) = write_back {
            if r.0 == value {
                return Ok(StoreAction::Drop);
            }
            if op == IrOp::LOOP || op.may_collect() || kills(calls, life, other, spared) {
                write_back = None;
            }
        }
        if op == IrOp::LREV && list_item_memory(buf, loc) {
            return Ok(StoreAction::Emit);
        }
        if op.is_memory_store() {
            let Some(stored) = store_loc(buf, other) else {
                return Ok(StoreAction::Emit);
            };
            match alias_in(buf, loc, stored, Some(now), Some(&mut memo)) {
                Alias::No => {}
                Alias::May => {
                    write_back = None;
                    if other.op2 != value {
                        return Ok(StoreAction::Emit);
                    }
                }
                Alias::Must => return Ok(earlier_store(buf, ins, loc, r, other, value)),
            }
        } else if (matches!(op, IrOp::CALLS | IrOp::CALLG) || op.is_atomic())
            && kills(calls, Life::Mutable, other, spared)
        {
            return Ok(StoreAction::Emit);
        }
    }
    Ok(StoreAction::Emit)
}

/// The store `ins` (of `value` to `loc`) after `other`, an earlier store at `r` to the same
/// location with no observer in between: dropped when `other` wrote the same value, and
/// `other` becomes a `NOP` when nothing after it could observe what it wrote.
fn earlier_store(buf: &mut IrBuf, ins: IrIns, loc: Loc, r: IrRef, other: IrIns, value: u16) -> StoreAction {
    if other.op2 == value && other.op() == ins.op() {
        return StoreAction::Drop;
    }
    if other.op() == ins.op() && unobserved(buf, loc, r) {
        buf.nop(r);
    }
    StoreAction::Emit
}

/// Folds a straight-line `FSTORE (FREF newobj, Field::HdrAux), K32(aux(new_used))` into
/// `NEWOBJ`'s initial `op2` count when no intervening guard, call, collection, or load can
/// observe `obj`'s old `hdr.aux` or inline slots, and every newly bound slot `[old_used..new_used)`
/// has already been stored.
fn coalesce_newobj_aux(buf: &mut IrBuf, obj: IrRef, val: IrRef) -> bool {
    if obj.is_const() || buf.op(obj) != IrOp::NEWOBJ || buf.op(val) != IrOp::K32 {
        return false;
    }
    let new_ins = buf.ins(obj);
    let Some(base_aux) = buf.allocation_shape(new_ins.ref1()) else {
        return false;
    };
    let capacity = base_aux & 0xff;
    let stored = buf.payload(val) as u32;
    let new_used = (stored >> 8) & 0xff;
    let old_used = u32::from(new_ins.op2);
    if new_used <= old_used
        || new_used > capacity
        || new_used > 64
        || stored != objects::instance::aux_with_used(base_aux, new_used)
    {
        return false;
    }
    let mut stored_mask: u64 = 0;
    let mut r = IrRef(obj.0 + 1);
    while r < buf.nins() {
        let other = buf.ins(r);
        let op = other.op();
        if other.t.is_guard()
            || op.may_collect()
            || op.is_call_point()
            || matches!(op, IrOp::LOOP | IrOp::POLL | IrOp::LREV)
        {
            return false;
        }
        if let Some(read) = load_loc(buf, other) {
            match read {
                Loc::Field {
                    obj: target,
                    field: Field::HdrAux,
                }
                | Loc::Inline { obj: target, .. }
                    if obj_alias(buf, target, obj) != Alias::No =>
                {
                    return false;
                }
                Loc::Raw { .. } => return false,
                _ => {}
            }
        }
        if op == IrOp::ISTORE
            && let Some(Loc::Inline {
                obj: target, index, ..
            }) = store_loc(buf, other)
            && target == obj
            && u32::from(index) < new_used
        {
            stored_mask |= 1_u64 << index;
        } else if op == IrOp::FSTORE
            && let Some(Loc::Field {
                obj: target,
                field: Field::HdrAux,
            }) = store_loc(buf, other)
            && obj_alias(buf, target, obj) != Alias::No
        {
            return false;
        }
        r = IrRef(r.0 + 1);
    }
    for slot in old_used..new_used {
        if stored_mask & (1_u64 << slot) == 0 {
            return false;
        }
    }
    if let Some(slot) = buf.ins_mut(obj) {
        slot.op2 = new_used as u16;
        return true;
    }
    false
}

/// Whether nothing after the store at `store` can observe the memory at `loc` it wrote: no
/// guard, no `LOOP`, no load that may alias, no call that may read memory (every call but a
/// pure `CALLN`).
fn unobserved(buf: &IrBuf, loc: Loc, store: IrRef) -> bool {
    let mut r = IrRef(store.0 + 1);
    while r < buf.nins() {
        let ins = buf.ins(r);
        let op = ins.op();
        if ins.t.is_guard()
            || matches!(op, IrOp::LOOP | IrOp::CALLG)
            || (op == IrOp::LREV && list_item_memory(buf, loc))
        {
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
