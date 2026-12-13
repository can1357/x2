//! `frozendict` (PEP 814): an immutable mapping over the dict storage.
//!
//! A frozendict is its own storage family whose object embeds a [`Dict`] at offset zero,
//! so `Gc::<Dict>::downcast` refuses it and no mutating dict API can reach it by accident.
//! Read-only code takes the embedded table through [`storage`] or [`frozen_storage`].

use core::cell::Cell;

use abi::{ObjKind, Value};
use gc::Tracer;

use crate::error::PyResult;
use crate::layout::Gc;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::typeobj::Type;
use crate::{HeapObject, container, hashing, int, set, tuple, typeops};

use super::methods::{copy_into, update_args};
use super::{Dict, len, next_item, repr as dict_repr};

/// An immutable dictionary: the dict table plus its cached hash.
#[repr(C)]
pub struct FrozenDict {
    /// The entries; never changed after construction.
    dict: Dict,
    table: super::Table,
    /// The cached `hash(self)`, valid when `hashed` is set.
    hash: Cell<i64>,
    hashed: Cell<bool>,
    /// Sealed literal hints (growth feedback and canonical key identities).
    pub(super) literal_flags: Cell<u8>,
    /// Assigned only to a sealed compiler literal; never exposed as a receiver shape.
    pub(super) literal_shape: Cell<u16>,
    /// Nonzero only on the destination template of a cached add-property transition.
    pub(super) transition_from: Cell<u16>,
    /// Low hash bits of exact string keys, set once when sealing a literal template.
    pub(super) key_filter: Cell<u16>,
    /// On the accessor form of a template only: bit `i` set when entry `i` is an accessor,
    /// whose value word in a receiver holds its halves, not a value. Every accessor of a
    /// form is among its first 64 entries.
    pub(super) accessor_entries: Cell<u64>,
}

// SAFETY: C layout with the dict (header first) at offset zero; zero cells are valid (an
// empty, unhashed table) and the embedded dict traces every live entry and its buffer.
unsafe impl HeapObject for FrozenDict {
    const KIND: ObjKind = ObjKind::FrozenDict;

    fn trace(&self, tracer: &mut Tracer) {
        self.dict.trace(tracer);
    }
}

impl FrozenDict {
    /// Offset of the sealed template's key filter, read by compiled property-miss guards.
    pub const KEY_FILTER_OFFSET: usize = core::mem::offset_of!(Self, key_filter);

    /// The embedded table, for the read-only dict operations.
    #[inline]
    pub(super) const fn table(this: Gc<Self>) -> Gc<Dict> {
        // SAFETY: `FrozenDict` is `repr(C)` with its `Dict` at offset zero, so the object's
        // header is the dict's header and the dict fields follow it as in a plain dict.
        // Dict operations read only the header's type and GC state, never its family, and
        // `Gc::<Dict>::value` tags the result `Kind::Obj` for the non-dict type.
        unsafe { Gc::from_header(this.header_ptr()) }
    }
}

/// Rebuilds a restored frozendict's index under the runtime's hash key, forgets its cached
/// hash and, for a sealed literal template, recomputes its key filter (ADR 0213).
///
/// # Errors
/// The exception of a hash, which a captured image never raises.
pub(crate) fn image_rehash(rt: &mut Rt, frozen: Gc<FrozenDict>) -> PyResult<()> {
    frozen.hashed.set(false);
    super::image_rehash(rt, FrozenDict::table(frozen))?;
    if frozen.literal_shape.get() != 0 {
        frozen
            .key_filter
            .set(super::literal::template_filter(rt, FrozenDict::table(frozen)));
    }
    Ok(())
}

/// The dict table behind `value`: a dict, a frozendict, or an instance of a subclass of
/// either; `None` for anything else.
#[inline]
pub fn storage(value: Value) -> Option<Gc<Dict>> {
    Gc::<Dict>::downcast(value).or_else(|| frozen_storage(value))
}

/// The dict table behind a frozendict (or an instance of a subclass); `None` otherwise.
#[inline]
pub fn frozen_storage(value: Value) -> Option<Gc<Dict>> {
    Gc::<FrozenDict>::downcast(value).map(FrozenDict::table)
}

/// Whether `dict` is the table of a frozendict.
#[inline]
pub(super) fn is_frozen(dict: Gc<Dict>) -> bool {
    dict.header().kind() == ObjKind::FrozenDict
}

/// Allocates an empty frozendict of type `ty` (frozendict or a subclass).
pub(super) fn allocate(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Gc<FrozenDict>> {
    let frozen = rt.alloc::<FrozenDict>(ty, size_of::<FrozenDict>())?;
    FrozenDict::table(frozen)
        .keys_version
        .set(super::KEYS_UNVERSIONED);
    Ok(frozen)
}

/// A new exact frozendict holding `source`'s items in order (a dict or frozendict table);
/// runs no Python code.
pub fn frozen_from_dict(rt: &mut Rt, source: Gc<Dict>) -> PyResult<Value> {
    let class = rt.ty(BuiltinType::FrozenDict);
    let frozen = allocate(rt, class)?;
    copy_into(rt, FrozenDict::table(frozen), source)?;
    Ok(frozen.value(rt))
}

/// `frozendict.__new__(cls, [mapping_or_iterable], /, **kwargs)`.
pub(super) fn frozen_new(rt: &mut Rt, cls: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(cls).expect("__new__ class checked");
    if ty == rt.ty(BuiltinType::FrozenDict)
        && args.len() == 1
        && typeops::keyword_count(names) == 0
        && rt.is_exact(args[0], BuiltinType::FrozenDict)
    {
        return Ok(args[0]);
    }
    let frozen = allocate(rt, ty)?;
    // Filled before anything else can see it; afterwards it never changes.
    update_args(rt, FrozenDict::table(frozen), args, names, "frozendict")?;
    Ok(frozen.value(rt))
}

/// `repr(frozendict)`: `frozendict({...})`, `frozendict()` when empty, with the type's name.
pub(super) fn frozen_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let table = frozen_storage(this).expect("frozendict descriptor checked receiver");
    let name = rt.type_name(this).to_string();
    if len(table) == 0 {
        return string::from_str(rt, &format!("{name}()"));
    }
    let items = dict_repr(rt, table)?;
    let items = Gc::<Str>::downcast(items).expect("repr is a string");
    string::from_str(rt, &format!("{name}({})", *items))
}

/// `hash(frozendict)`: the hash of `frozenset(self.items())`, cached once computed.
pub(super) fn frozen_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let frozen = Gc::<FrozenDict>::downcast(this).expect("frozendict descriptor receiver");
    if !frozen.hashed.get() {
        rt.check_native_stack(" while hashing a frozendict")?;
        let table = FrozenDict::table(frozen);
        let mut hashes = Vec::with_capacity(len(table));
        let mut cursor = 0;
        while let Some((key, value)) = next_item(table, &mut cursor) {
            let key_hash = hashing::hash(rt, key)?;
            let value_hash = hashing::hash(rt, value)?;
            hashes.push(tuple::pair_hash(key_hash, value_hash));
        }
        frozen
            .hash
            .set(set::frozenset_hash(hashes.iter().copied(), hashes.len()));
        frozen.hashed.set(true);
    }
    int::from_i64(rt, frozen.hash.get())
}

/// `frozendict.copy()`: the frozendict itself when exact, else an exact frozendict copy.
pub(super) fn frozen_copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if rt.is_exact(this, BuiltinType::FrozenDict) {
        return Ok(this);
    }
    let table = frozen_storage(this).expect("frozendict descriptor checked receiver");
    frozen_from_dict(rt, table)
}

/// `frozendict.__getnewargs__()`: `(dict(self),)`, the argument `copyreg.__newobj__` passes.
pub(super) fn frozen_getnewargs(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let table = frozen_storage(this).expect("frozendict descriptor checked receiver");
    let items = super::copy(rt, table)?;
    tuple::from_slice(rt, &[items])
}

/// `cls.fromkeys(iterable, value=None, /)` for frozendict and its subclasses.
///
/// As in CPython, a subclass is first called with no arguments, then with the exact
/// frozendict built from the keys.
pub(super) fn frozen_fromkeys(rt: &mut Rt, cls: Value, args: &[Value]) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(cls).expect("classmethod receiver");
    let exact = ty == rt.ty(BuiltinType::FrozenDict);
    if !exact {
        typeops::call_type(rt, ty, &[], Value::NONE)?;
    }
    let class = rt.ty(BuiltinType::FrozenDict);
    let frozen = allocate(rt, class)?;
    let table = FrozenDict::table(frozen);
    let default = args.get(1).copied().unwrap_or(Value::NONE);
    let iterator = container::iter(rt, args[0])?;
    while let Some(key) = container::next(rt, iterator)? {
        super::setitem(rt, table, key, default)?;
    }
    let result = frozen.value(rt);
    if exact {
        return Ok(result);
    }
    typeops::call_type(rt, ty, &[result], Value::NONE)
}
