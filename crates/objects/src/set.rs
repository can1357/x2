//! Open-addressed mutable sets and immutable, hash-cached frozensets.

use core::cell::Cell;
use core::ptr::null_mut;

use abi::{GcHeader, ObjKind, Value};
use gc::Tracer;

use crate::compare;
use crate::container;
use crate::dict::{self, Dict, container_hash};
use crate::{
    BuiltinType, ErrArg, Exc, Gc, HeapObject, InstanceLayout, PyResult, Rt, Type, ValueCell,
};

mod methods;

#[derive(Clone, Copy)]
struct Entry {
    hash: i64,
    key: Value,
}

#[repr(C)]
struct Table {
    entries: Cell<*mut Entry>,
    cap: Cell<usize>,
    used: Cell<usize>,
    filled: Cell<usize>,
    mutations: Cell<u64>,
    finger: Cell<usize>,
}

impl Table {
    const fn entry(&self, index: usize) -> Entry {
        // SAFETY: all buckets below cap are initialized, and the copy outlives no buffer borrow.
        unsafe { self.entries.get().add(index).read() }
    }

    fn trace(&self, tracer: &mut Tracer) {
        tracer.buffer(self.entries.get());
        for index in 0..self.cap.get() {
            let key = self.entry(index).key;
            if !key.is_unbound() && !key.is_missing() {
                tracer.value(key);
            }
        }
    }
}

/// The mutable set storage family.
#[repr(C)]
pub struct Set {
    header: GcHeader,
    table: Table,
}

// SAFETY: C layout, zero-valid cells, traced table and its heap buffer.
unsafe impl HeapObject for Set {
    const KIND: ObjKind = ObjKind::Set;
    fn trace(&self, tracer: &mut Tracer) {
        self.table.trace(tracer);
    }
}

/// The immutable set storage family with an order-independent cached hash.
#[repr(C)]
pub struct FrozenSet {
    header: GcHeader,
    table: Table,
    hash: Cell<i64>,
    hashed: Cell<bool>,
}

// SAFETY: C layout, zero-valid cells, traced table and its heap buffer.
unsafe impl HeapObject for FrozenSet {
    const KIND: ObjKind = ObjKind::FrozenSet;
    fn trace(&self, tracer: &mut Tracer) {
        self.table.trace(tracer);
    }
}

#[derive(Clone, Copy)]
enum SetRef {
    Mutable(Gc<Set>),
    Frozen(Gc<FrozenSet>),
}

impl SetRef {
    fn downcast(value: Value) -> Option<Self> {
        Gc::<Set>::downcast(value)
            .map(Self::Mutable)
            .or_else(|| Gc::<FrozenSet>::downcast(value).map(Self::Frozen))
    }

    fn table(&self) -> &Table {
        match self {
            Self::Mutable(s) => &s.table,
            Self::Frozen(s) => &s.table,
        }
    }

    fn value(self, rt: &Rt) -> Value {
        match self {
            Self::Mutable(s) => s.value(rt),
            Self::Frozen(s) => s.value(rt),
        }
    }

    fn barrier(self, rt: &Rt) {
        match self {
            Self::Mutable(s) => rt.barrier(s),
            Self::Frozen(s) => rt.barrier(s),
        }
    }
}

struct Probe {
    slot: usize,
    base: usize,
    perturb: usize,
    mask: usize,
    linear: usize,
}

impl Probe {
    const fn new(hash: i64, cap: usize) -> Self {
        let mask = cap - 1;
        let slot = hash as usize & mask;
        Self {
            slot,
            base: slot,
            perturb: hash as usize,
            mask,
            linear: if slot + 9 <= mask { 9 } else { 0 },
        }
    }

    const fn advance(&mut self) {
        if self.linear != 0 {
            self.slot += 1;
            self.linear -= 1;
            return;
        }
        self.perturb >>= 5;
        // The perturb recurrence uses the start of the preceding linear run, not its last bucket.
        self.slot = self
            .base
            .wrapping_mul(5)
            .wrapping_add(1)
            .wrapping_add(self.perturb)
            & self.mask;
        self.base = self.slot;
        self.linear = if self.slot + 9 <= self.mask { 9 } else { 0 };
    }
}

#[derive(Clone, Copy)]
enum Location {
    Found(usize),
    Vacant(usize),
    Empty,
}

fn locate(rt: &mut Rt, set: SetRef, key: Value, hash: i64) -> PyResult<Location> {
    'restart: loop {
        let table = set.table();
        if table.cap.get() == 0 {
            return Ok(Location::Empty);
        }
        let epoch = table.mutations.get();
        let mut probe = Probe::new(hash, table.cap.get());
        let mut vacant = None;
        loop {
            let entry = table.entry(probe.slot);
            if entry.key.is_unbound() {
                return Ok(Location::Vacant(vacant.unwrap_or(probe.slot)));
            }
            if entry.key.is_missing() {
                // The first dummy on the probe path receives an insertion, as in CPython: a
                // later one would leave the key behind more dummies for every future lookup.
                vacant.get_or_insert(probe.slot);
            } else if entry.key == key {
                return Ok(Location::Found(probe.slot));
            } else if entry.hash == hash {
                let equal = compare::eq(rt, entry.key, key)?;
                if table.mutations.get() != epoch {
                    continue 'restart;
                }
                if equal {
                    return Ok(Location::Found(probe.slot));
                }
            }
            probe.advance();
        }
    }
}

fn store(rt: &Rt, set: SetRef, index: usize, entry: Entry) {
    // SAFETY: caller reserves this initialized bucket, no callback occurs before the barrier.
    unsafe { set.table().entries.get().add(index).write(entry) };
    set.barrier(rt);
}

fn resize(rt: &mut Rt, set: SetRef, cap: usize) -> PyResult<()> {
    let fresh = rt.heap_buffer::<Entry>(cap)?;
    for index in 0..cap {
        // SAFETY: initializes every bucket of the fresh buffer before publication.
        unsafe {
            fresh.as_ptr().add(index).write(Entry {
                hash: 0,
                key: Value::UNBOUND,
            });
        };
    }
    let table = set.table();
    let old_cap = table.cap.get();
    for index in 0..old_cap {
        let entry = table.entry(index);
        if entry.key.is_unbound() || entry.key.is_missing() {
            continue;
        }
        // SAFETY: the fresh buffer has `cap` initialised buckets and room for every entry.
        unsafe { place(fresh.as_ptr(), cap, entry) };
    }
    table.entries.set(fresh.as_ptr());
    table.cap.set(cap);
    table.filled.set(table.used.get());
    table.mutations.set(table.mutations.get().wrapping_add(1));
    // The old buffer is no longer reported, so the collector reclaims it.
    set.barrier(rt);
    Ok(())
}

/// Stores `entry` in the first empty bucket of its probe sequence (a table without
/// dummies on the way, or none that matter: the entry is known to be absent).
///
/// # Safety
/// `entries` holds `cap` initialised buckets, at least one of them empty, and nothing else
/// reads or writes them meanwhile.
const unsafe fn place(entries: *mut Entry, cap: usize, entry: Entry) {
    let mut probe = Probe::new(entry.hash, cap);
    loop {
        // SAFETY: the probe stays below `cap`.
        let bucket = unsafe { entries.add(probe.slot) };
        // SAFETY: as above; buckets are initialised.
        if unsafe { bucket.read() }.key.is_unbound() {
            // SAFETY: as above.
            unsafe { bucket.write(entry) };
            return;
        }
        probe.advance();
    }
}

/// The largest table [`compact`] rebuilds in place, through a stack copy of its entries.
const COMPACT_MAX: usize = 64;

/// Rebuilds a small table in place once deleted slots exceed an eighth of it. Add/remove
/// churn (backtracking search) otherwise leaves dummies that every miss walks past until
/// the next resize; with this, lookups stay near one probe. Allocates nothing and runs no
/// Python (hashes are stored).
fn compact(rt: &Rt, set: SetRef) {
    let table = set.table();
    let cap = table.cap.get();
    if cap > COMPACT_MAX || (table.filled.get() - table.used.get()) * 8 <= cap {
        return;
    }
    let empty = Entry {
        hash: 0,
        key: Value::UNBOUND,
    };
    let mut live = [empty; COMPACT_MAX];
    let mut count = 0;
    let entries = table.entries.get();
    for index in 0..cap {
        let entry = table.entry(index);
        if !entry.key.is_unbound() && !entry.key.is_missing() {
            live[count] = entry;
            count += 1;
        }
        // SAFETY: `index < cap`; the live entries are kept in `live` (a stack root).
        unsafe { entries.add(index).write(empty) };
    }
    for &entry in &live[..count] {
        // SAFETY: the table now has `cap` empty buckets for at most `cap - 1` entries.
        unsafe { place(entries, cap, entry) };
    }
    table.filled.set(count);
    set.barrier(rt);
}

fn add_hash(rt: &mut Rt, set: SetRef, key: Value, hash: i64) -> PyResult<()> {
    let vacant = locate(rt, set, key, hash)?;
    if matches!(vacant, Location::Found(_)) {
        return Ok(());
    }
    let table = set.table();
    let index = if table.cap.get() == 0 {
        resize(rt, set, 8)?;
        hash as usize & 7
    } else {
        let Location::Vacant(index) = vacant else {
            unreachable!("allocated set table")
        };
        index
    };
    let was_empty = table.entry(index).key.is_unbound();
    if was_empty {
        table.filled.set(table.filled.get() + 1);
    }
    store(rt, set, index, Entry { hash, key });
    table.used.set(table.used.get() + 1);
    table.mutations.set(table.mutations.get().wrapping_add(1));
    if was_empty && table.filled.get() * 5 >= (table.cap.get() - 1) * 3 {
        // Insertion precedes rebuilding, and dummy reuse does not trigger a rebuild.
        // Both details affect the bucket positions an already-live iterator visits.
        let factor = if table.used.get() > 50_000 { 2 } else { 4 };
        let minimum = table
            .used
            .get()
            .checked_mul(factor)
            .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
        let mut cap = 8_usize;
        while cap <= minimum {
            cap = cap
                .checked_mul(2)
                .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
        }
        resize(rt, set, cap)?;
    }
    Ok(())
}

fn remove_hash(rt: &mut Rt, set: SetRef, key: Value, hash: i64) -> PyResult<bool> {
    if let Location::Found(index) = locate(rt, set, key, hash)? {
        remove_index(rt, set, index);
        compact(rt, set);
        return Ok(true);
    }
    Ok(false)
}

fn remove_index(rt: &Rt, set: SetRef, index: usize) -> Value {
    let table = set.table();
    let old = table.entry(index).key;
    store(
        rt,
        set,
        index,
        Entry {
            hash: 0,
            key: Value::MISSING,
        },
    );
    table.used.set(table.used.get() - 1);
    table.mutations.set(table.mutations.get().wrapping_add(1));
    old
}

fn clear(set: SetRef) {
    let table = set.table();
    table.entries.set(null_mut());
    table.cap.set(0);
    table.used.set(0);
    table.filled.set(0);
    table.finger.set(0);
    table.mutations.set(table.mutations.get().wrapping_add(1));
}

fn allocate(rt: &mut Rt, ty: Gc<Type>) -> PyResult<SetRef> {
    if ty.layout().kind == Some(ObjKind::FrozenSet) {
        rt.alloc::<FrozenSet>(ty, size_of::<FrozenSet>())
            .map(SetRef::Frozen)
    } else {
        rt.alloc::<Set>(ty, size_of::<Set>()).map(SetRef::Mutable)
    }
}

/// Registers sets, frozensets and their iterator family.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<Set>();
    rt.register_kind::<FrozenSet>();
    rt.register_kind::<SetIter>();
    for (id, size, methods) in [
        (BuiltinType::Set, size_of::<Set>(), methods::SET_METHODS),
        (
            BuiltinType::FrozenSet,
            size_of::<FrozenSet>(),
            methods::FROZEN_METHODS,
        ),
        (
            BuiltinType::SetIterator,
            size_of::<SetIter>(),
            methods::ITER_METHODS,
        ),
    ] {
        rt.set_builtin_layout(
            id,
            InstanceLayout {
                basic_size: size as u32,
                ..InstanceLayout::family(id.spec().kind)
            },
        );
        rt.set_builtin_methods(id, methods);
    }
    Ok(())
}

/// Creates an empty exact mutable set.
pub fn new(rt: &mut Rt) -> PyResult<Value> {
    Ok({
        let mapping_arg_0 = rt.ty(BuiltinType::Set);
        allocate(rt, mapping_arg_0)
    }?
    .value(rt))
}

/// Adds a hashable value, preserving an existing equal object's identity.
pub fn add(rt: &mut Rt, set: Gc<Set>, value: Value) -> PyResult<()> {
    let hash = container_hash(rt, value, "set element")?;
    add_hash(rt, SetRef::Mutable(set), value, hash)
}

/// Adds all elements of an iterable, using cached hashes for exact builtin containers.
pub fn update(rt: &mut Rt, target: Gc<Set>, source: Value) -> PyResult<()> {
    iterable_into(rt, SetRef::Mutable(target), source)
}

fn iterable_into(rt: &mut Rt, target: SetRef, source: Value) -> PyResult<()> {
    if let Some(source_dict) = Gc::<Dict>::exact(source) {
        let mut cursor = 0;
        while let Some((key, hash)) = dict::next_key_hash(rt, source_dict, &mut cursor) {
            add_hash(rt, target, key, hash)?;
        }
        return Ok(());
    }
    if let Some(source_set) = SetRef::downcast(source) {
        if source == target.value(rt) {
            return Ok(());
        }
        if target.table().used.get() == 0 {
            if source_set.table().cap.get() != 0 {
                resize(rt, target, source_set.table().cap.get())?;
                for index in 0..source_set.table().cap.get() {
                    store(rt, target, index, source_set.table().entry(index));
                }
                target.table().used.set(source_set.table().used.get());
                target.table().filled.set(source_set.table().filled.get());
            }
            return Ok(());
        }
        let mut index = 0;
        while index < source_set.table().cap.get() {
            let entry = source_set.table().entry(index);
            index += 1;
            if entry.key.is_unbound() || entry.key.is_missing() {
                continue;
            }
            add_hash(rt, target, entry.key, entry.hash)?;
        }
        return Ok(());
    }
    let iterator = container::iter(rt, source)?;
    while let Some(key) = container::next(rt, iterator)? {
        let hash = container_hash(rt, key, "set element")?;
        add_hash(rt, target, key, hash)?;
    }
    Ok(())
}

fn as_frozen(rt: &mut Rt, source: Value) -> PyResult<Value> {
    let frozen = {
        let mapping_arg_0 = rt.ty(BuiltinType::FrozenSet);
        allocate(rt, mapping_arg_0)
    }?;
    iterable_into(rt, frozen, source)?;
    Ok(frozen.value(rt))
}

fn search_key(rt: &mut Rt, key: Value) -> PyResult<(Value, i64)> {
    match container_hash(rt, key, "set element") {
        Ok(hash) => Ok((key, hash)),
        Err(_) if Gc::<Set>::downcast(key).is_some() && rt.catch(Exc::TypeError) => {
            let frozen = as_frozen(rt, key)?;
            let hash = frozen_hash(Gc::<FrozenSet>::downcast(frozen).expect("new frozenset"));
            Ok((frozen, hash))
        }
        Err(error) => Err(error),
    }
}

fn contains(rt: &mut Rt, set: SetRef, key: Value) -> PyResult<bool> {
    if let Some(found) = contains_fast(rt, set, key) {
        return Ok(found);
    }
    let (key, hash) = search_key(rt, key)?;
    Ok(matches!(locate(rt, set, key, hash)?, Location::Found(_)))
}

/// Membership of an immediate number or exact string without Python callbacks: `None` when
/// the key or a candidate with an equal hash needs the general protocol.
#[inline]
fn contains_fast(rt: &Rt, set: SetRef, key: Value) -> Option<bool> {
    let hash = dict::fast_key_hash(rt, key)?;
    let table = set.table();
    if table.cap.get() == 0 {
        return Some(false);
    }
    let mut probe = Probe::new(hash, table.cap.get());
    loop {
        let entry = table.entry(probe.slot);
        if entry.key.is_unbound() {
            return Some(false);
        }
        if entry.key == key {
            return Some(true);
        }
        if !entry.key.is_missing() && entry.hash == hash && dict::fast_key_eq(entry.key, key)? {
            return Some(true);
        }
        probe.advance();
    }
}

/// `key in container` for an exact `set` or `frozenset`, without allocating or running Python.
///
/// `key in container` for an exact `set` or `frozenset` and an immediate number or exact
/// `str` key, with no allocation and no Python: `None` is a guard miss (another container or
/// key type, or a candidate with an equal hash that needs the general protocol).
///
/// The interpreter's `in` handlers call it inline before the generic path.
#[inline]
pub fn lookup_fast(rt: &Rt, container: Value, key: Value) -> Option<bool> {
    let set = if rt.is_exact(container, BuiltinType::Set) {
        SetRef::Mutable(Gc::<Set>::downcast(container)?)
    } else if rt.is_exact(container, BuiltinType::FrozenSet) {
        SetRef::Frozen(Gc::<FrozenSet>::downcast(container)?)
    } else {
        return None;
    };
    contains_fast(rt, set, key)
}

/// `item in container` for an exact `set` or `frozenset`: `None` when `container` is not one
/// (subclasses may override `__contains__`). The shared `in` operator uses it before the
/// slot call.
pub fn contains_exact(rt: &mut Rt, container: Value, item: Value) -> Option<PyResult<bool>> {
    let ty = rt.type_of(container);
    let set = if ty == rt.ty(BuiltinType::Set) {
        SetRef::Mutable(Gc::<Set>::downcast(container)?)
    } else if ty == rt.ty(BuiltinType::FrozenSet) {
        SetRef::Frozen(Gc::<FrozenSet>::downcast(container)?)
    } else {
        return None;
    };
    Some(contains(rt, set, item))
}

const fn shuffle(hash: u64) -> u64 {
    ((hash ^ 0x055b_4db3) ^ hash.wrapping_shl(16)).wrapping_mul(3_644_798_167)
}

fn frozen_hash(set: Gc<FrozenSet>) -> i64 {
    if set.hashed.get() {
        return set.hash.get();
    }
    let mut hash = 0_u64;
    for index in 0..set.table.cap.get() {
        let entry = set.table.entry(index);
        if !entry.key.is_unbound() && !entry.key.is_missing() {
            hash ^= shuffle(entry.hash as u64);
        }
    }
    hash ^= (set.table.used.get() as u64 + 1).wrapping_mul(1_927_868_237);
    hash ^= (hash >> 11) ^ (hash >> 25);
    hash = hash.wrapping_mul(69_069).wrapping_add(907_133_923);
    let hash = if hash == u64::MAX {
        590_923_713
    } else {
        hash as i64
    };
    set.hash.set(hash);
    set.hashed.set(true);
    hash
}

/// Iterator over a set's open-addressing buckets.
#[repr(C)]
pub struct SetIter {
    header: GcHeader,
    set: ValueCell,
    size: Cell<usize>,
    cursor: Cell<usize>,
    remaining: Cell<isize>,
    failed: Cell<bool>,
}

// SAFETY: C layout, zero-valid cells and the only object edge is traced.
unsafe impl HeapObject for SetIter {
    const KIND: ObjKind = ObjKind::SetIter;
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.set.get());
    }
}

fn iterator(rt: &mut Rt, set: SetRef) -> PyResult<Value> {
    let it = rt.alloc::<SetIter>(rt.ty(BuiltinType::SetIterator), size_of::<SetIter>())?;
    it.set.set(rt, it, set.value(rt));
    it.size.set(set.table().used.get());
    it.remaining.set(it.size.get() as isize);
    Ok(it.value(rt))
}

fn next_key(set: SetRef, cursor: &mut usize) -> Option<Value> {
    while *cursor < set.table().cap.get() {
        let key = set.table().entry(*cursor).key;
        *cursor += 1;
        if !key.is_unbound() && !key.is_missing() {
            return Some(key);
        }
    }
    None
}

/// Advances a set iterator, reporting size changes without retaining stale bucket pointers.
pub fn iter_next(rt: &mut Rt, it: Gc<SetIter>) -> PyResult<Option<Value>> {
    let Some(set) = SetRef::downcast(it.set.get()) else {
        return Ok(None);
    };
    if it.failed.get() || set.table().used.get() != it.size.get() {
        it.failed.set(true);
        return Err(rt.raise(Exc::RuntimeError, "Set changed size during iteration"));
    }
    let mut cursor = it.cursor.get();
    let key = next_key(set, &mut cursor);
    it.cursor.set(cursor);
    if let Some(key) = key {
        it.remaining.set(it.remaining.get() - 1);
        Ok(Some(key))
    } else {
        it.set.set_immediate(Value::NONE);
        Ok(None)
    }
}
