//! Immutable inline sequences and CPython-compatible tuple hashing.
use core::cell::Cell;
use core::ptr;

use abi::{GcHeader, ObjKind, Value};
use gc::Tracer;

use crate::compare::{self, RichOp};
use crate::error::{ErrArg, Exc, PyResult};
use crate::hashing;
use crate::int;
use crate::layout::{Gc, HeapObject, copy_values};
use crate::list;
use crate::names::Slot;
use crate::number;
use crate::registry::BuiltinType;
use crate::repr;
use crate::runtime::Rt;
use crate::seqiter;
use crate::slice::{self, Slice};
use crate::string::{self, Str};
use crate::typeobj::{InstanceLayout, MethodDef, NativeFn, Type, TypeFlags};
use crate::typeops;

/// A fixed-size sequence whose values follow the header and length inline.
#[repr(C)]
pub struct Tuple {
    header: GcHeader,
    len: Cell<usize>,
}

impl Tuple {
    /// Byte offset of the length word, for machine code (the baseline tier).
    pub const LEN_OFFSET: usize = core::mem::offset_of!(Self, len);
    /// Byte offset of the first inline item, for machine code (the baseline tier).
    pub const ITEMS_OFFSET: usize = size_of::<Self>();
}

// SAFETY: header first, zero-valid length, exact variable size and inline traced values.
unsafe impl HeapObject for Tuple {
    const KIND: ObjKind = ObjKind::Tuple;
    fn size(&self) -> usize {
        size_of::<Self>() + self.len.get() * size_of::<Value>()
    }
    fn trace(&self, tracer: &mut Tracer) {
        // SAFETY: allocation includes len zero-initialised or constructed values inline.
        tracer.values(unsafe {
            core::slice::from_raw_parts(
                (ptr::from_ref(self)).add(1).cast::<Value>(),
                self.len.get(),
            )
        });
    }
}
/// Registers tuple storage, namespace and the canonical empty tuple.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<Tuple>();
    rt.set_builtin_layout(BuiltinType::Tuple, InstanceLayout::family(ObjKind::Tuple));
    rt.set_builtin_methods(BuiltinType::Tuple, METHODS);
    let empty = allocate_exact(rt, 0)?;
    rt.shared.get_mut().consts.empty_tuple = empty.value(rt);
    Ok(())
}

fn content_size(rt: &mut Rt, count: usize) -> PyResult<usize> {
    count
        .checked_mul(size_of::<Value>())
        .and_then(|n| n.checked_add(size_of::<Tuple>()))
        .filter(|&n| isize::try_from(n).is_ok())
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))
}

fn allocate(rt: &mut Rt, ty: Gc<Type>, count: usize) -> PyResult<Gc<Tuple>> {
    let size = content_size(rt, count)?;
    let result: Gc<Tuple> = rt.alloc(ty, size)?;
    result.len.set(count);
    Ok(result)
}

fn allocate_exact(rt: &mut Rt, count: usize) -> PyResult<Gc<Tuple>> {
    let ty = rt.ty(BuiltinType::Tuple);
    allocate(rt, ty, count)
}

#[inline]
fn store(rt: &Rt, tuple: Gc<Tuple>, index: usize, value: Value) {
    // SAFETY: internal construction only, index lies in the allocated inline payload.
    unsafe {
        tuple
            .as_ptr()
            .add(1)
            .cast::<Value>()
            .add(index)
            .write(value);
    };
    rt.barrier(tuple);
}

/// Copies already rooted values into a new exact tuple, canonicalising the empty case.
pub fn from_slice(rt: &mut Rt, values: &[Value]) -> PyResult<Value> {
    // Closures and pairs: a constant size, whose size class and copy fold.
    match *values {
        [] => return Ok(rt.shared.get_mut().consts.empty_tuple),
        [a] => return from_array(rt, [a]),
        [a, b] => return from_array(rt, [a, b]),
        [a, b, c] => return from_array(rt, [a, b, c]),
        [a, b, c, d] => return from_array(rt, [a, b, c, d]),
        _ => {}
    }
    let count = values.len();
    let size = content_size(rt, count)?;
    let ty = rt.ty(BuiltinType::Tuple);
    // SAFETY: the length and every item, all the content the trace and size functions read,
    // are written below before anything can allocate.
    let result: Gc<Tuple> = unsafe { rt.alloc_uninit(ty, size)? };
    let items = result.as_ptr().wrapping_add(1).cast::<Value>();
    // SAFETY: fresh object with room for `count` items after the length; the rooted input
    // does not overlap it.
    unsafe {
        (&raw mut (*result.as_ptr()).len).write(Cell::new(count));
        copy_values(values.as_ptr(), items, count);
    }
    rt.barrier(result);
    Ok(result.value(rt))
}

/// [`from_slice`] of one to four values for callers that must not collect: `None`, having
/// made nothing visible, unless the heap grants the tuple without collecting.
#[inline(always)]
pub fn try_from_slice(rt: &mut Rt, values: &[Value]) -> Option<Value> {
    match *values {
        [a] => try_from_array(rt, [a]),
        [a, b] => try_from_array(rt, [a, b]),
        [a, b, c] => try_from_array(rt, [a, b, c]),
        [a, b, c, d] => try_from_array(rt, [a, b, c, d]),
        _ => None,
    }
}

/// A new exact tuple of `count` (not zero) items, each `fill`, for a closure environment
/// ([`set_environment_item`]) made by a caller that must not collect: `None`, having made
/// nothing visible, unless the heap grants the tuple without collecting.
#[inline(always)]
pub fn try_filled(rt: &mut Rt, count: usize, fill: Value) -> Option<Gc<Tuple>> {
    let ty = rt.ty(BuiltinType::Tuple);
    let size = size_of::<Tuple>() + count * size_of::<Value>();
    let header = rt.heap_mut().try_alloc_granted(abi::ObjKind::Tuple, ty.as_ptr().cast(), size)?;
    // SAFETY: a fresh zeroed exact tuple with room for `count` items after the length.
    let result = unsafe { Gc::<Tuple>::from_header(header) };
    let items = result.as_ptr().wrapping_add(1).cast::<Value>();
    // SAFETY: as above; nothing allocates before every item is written.
    unsafe {
        (&raw mut (*result.as_ptr()).len).write(Cell::new(count));
        for index in 0..count {
            items.add(index).write(fill);
        }
    }
    rt.barrier(result);
    Some(result)
}

/// [`try_filled`] for callers that may collect.
pub fn filled(rt: &mut Rt, count: usize, fill: Value) -> PyResult<Gc<Tuple>> {
    let size = content_size(rt, count)?;
    let ty = rt.ty(BuiltinType::Tuple);
    // SAFETY: the length and every item, all the content the trace and size functions read,
    // are written below before anything can allocate.
    let result: Gc<Tuple> = unsafe { rt.alloc_uninit(ty, size)? };
    let items = result.as_ptr().wrapping_add(1).cast::<Value>();
    // SAFETY: fresh object with room for `count` items after the length.
    unsafe {
        (&raw mut (*result.as_ptr()).len).write(Cell::new(count));
        for index in 0..count {
            items.add(index).write(fill);
        }
    }
    rt.barrier(result);
    Ok(result)
}

/// Stores entry `index` of a closure environment ([`try_filled`]): the one tuple the code
/// that made it keeps writing, each entry before any function that reads it exists. The
/// caller follows its stores with [`Rt::barrier`] on the tuple.
///
/// # Safety
/// `index` is in bounds and no borrowed slice of the tuple's items is live.
#[inline(always)]
pub unsafe fn set_environment_item(tuple: Gc<Tuple>, index: usize, value: Value) {
    debug_assert!(index < len(tuple), "environment store out of bounds");
    // SAFETY: caller contract.
    unsafe { tuple.as_ptr().add(1).cast::<Value>().add(index).write(value) };
}

#[inline(always)]
fn try_from_array<const N: usize>(rt: &mut Rt, values: [Value; N]) -> Option<Value> {
    let ty = rt.ty(BuiltinType::Tuple);
    let size = size_of::<Tuple>() + N * size_of::<Value>();
    let header = rt.heap_mut().try_alloc_granted(abi::ObjKind::Tuple, ty.as_ptr().cast(), size)?;
    // SAFETY: a fresh zeroed exact tuple with room for `N` items after the length.
    let result = unsafe { Gc::<Tuple>::from_header(header) };
    let items = result.as_ptr().wrapping_add(1).cast::<Value>();
    // SAFETY: as above.
    unsafe {
        (&raw mut (*result.as_ptr()).len).write(Cell::new(N));
        items.cast::<[Value; N]>().write(values);
    }
    rt.barrier(result);
    Some(result.value(rt))
}

/// [`from_slice`] of `N` values, out of line per length.
#[inline(never)]
fn from_array<const N: usize>(rt: &mut Rt, values: [Value; N]) -> PyResult<Value> {
    let size = size_of::<Tuple>() + N * size_of::<Value>();
    let ty = rt.ty(BuiltinType::Tuple);
    // The caller roots the values (`from_slice`); the collector does not move them.
    // SAFETY: the length and every item, all the content the trace and size functions read,
    // are written below before anything can allocate.
    let result: Gc<Tuple> = unsafe { rt.alloc_uninit(ty, size)? };
    let items = result.as_ptr().wrapping_add(1).cast::<Value>();
    // SAFETY: fresh object with room for `N` items after the length.
    unsafe {
        (&raw mut (*result.as_ptr()).len).write(Cell::new(N));
        items.cast::<[Value; N]>().write(values);
    }
    rt.barrier(result);
    Ok(result.value(rt))
}

/// Returns a new exact tuple with one item before the elements of `tail`.
pub(crate) fn prepend(rt: &mut Rt, head: Value, tail: Gc<Tuple>) -> PyResult<Value> {
    let count = len(tail) + 1;
    let size = content_size(rt, count)?;
    let ty = rt.ty(BuiltinType::Tuple);
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, head);
        roots.set(1, tail.value(rt));
        // SAFETY: the size and trace fields are all written before the next safepoint.
        let result: Gc<Tuple> = unsafe { rt.alloc_uninit(ty, size)? };
        let items = result.as_ptr().wrapping_add(1).cast::<Value>();
        // SAFETY: `items` has room for `count` values and does not overlap the rooted tail.
        unsafe {
            (&raw mut (*result.as_ptr()).len).write(Cell::new(count));
            items.write(head);
            copy_values(as_slice(&tail).as_ptr(), items.add(1), count - 1);
        }
        rt.barrier(result);
        Ok(result.value(rt))
    })
}

/// Allocates a construction-private tuple with every element initially None.
pub fn new_uninitialized(rt: &mut Rt, length: usize) -> PyResult<Gc<Tuple>> {
    if length == 0 {
        return Ok(
            Gc::<Tuple>::downcast(rt.shared.get_mut().consts.empty_tuple)
                .expect("empty tuple singleton"),
        );
    }
    let ty = rt.ty(BuiltinType::Tuple);
    new_with_type(rt, ty, length)
}

/// Allocates a private, traced table whose initially zeroed entries are `0.0`.
pub fn new_private_table(rt: &mut Rt, length: usize) -> PyResult<Gc<Tuple>> {
    let table = allocate_exact(rt, length)?;
    // SAFETY: a fresh exact tuple; its auxiliary word belongs to this family.
    unsafe { (*table.header_ptr().as_ptr()).set_aux(1) };
    Ok(table)
}

/// Allocates a private table ([`new_private_table`]) of `length` entries, each `fill`.
pub fn new_filled_private_table(rt: &mut Rt, length: usize, fill: Value) -> PyResult<Gc<Tuple>> {
    let table = new_private_table(rt, length)?;
    // SAFETY: the writes stay inside the fresh table's `length` inline items; the barrier
    // follows.
    unsafe {
        let items = table.as_ptr().add(1).cast::<Value>();
        for index in 0..length {
            items.add(index).write(fill);
        }
    }
    rt.barrier(table);
    Ok(table)
}

/// Stores `value` at `index` of the private table `table` ([`new_private_table`]).
///
/// # Panics
/// Panics if `index` is out of bounds.
#[inline]
pub fn set_private_item(rt: &Rt, table: Gc<Tuple>, index: usize, value: Value) {
    debug_assert!(is_private_table(table), "store into a shared tuple");
    assert!(index < len(table), "private table store out of bounds");
    store(rt, table, index, value);
}

/// Whether this tuple is an interpreter-private table, excluded from Python GC inspection.
pub const fn is_private_table(tuple: Gc<Tuple>) -> bool {
    tuple.header().aux() == 1
}

/// Allocates tuple-family construction storage with None elements and the type's fields.
pub fn new_with_type(rt: &mut Rt, ty: Gc<Type>, length: usize) -> PyResult<Gc<Tuple>> {
    let tuple = allocate(rt, ty, length)?;
    for index in 0..length {
        store(rt, tuple, index, Value::NONE);
    }
    Ok(tuple)
}

/// Initialises one element of a tuple still private to its constructor.
///
/// # Safety
/// The tuple must remain construction-private: no Python code or hashing may observe it,
/// and no borrowed element slice or reference may exist while this writes its storage.
///
/// # Panics
/// Panics if `index` is outside the allocated tuple length.
pub unsafe fn set_initial_item(rt: &Rt, tuple: Gc<Tuple>, index: usize, value: Value) {
    assert!(index < len(tuple), "tuple initial item index out of bounds");
    store(rt, tuple, index, value);
}

/// Returns the immutable tuple length.
#[inline]
pub fn len(tuple: Gc<Tuple>) -> usize {
    tuple.len.get()
}

/// Borrows immutable inline elements for the lifetime of the rooted tuple handle.
#[inline]
pub fn as_slice(tuple: &Gc<Tuple>) -> &[Value] {
    // SAFETY: the live borrowed handle retains this nonmoving tuple, whose inline payload
    // contains len initialised values and cannot be changed after construction.
    unsafe { core::slice::from_raw_parts(tuple.as_ptr().add(1).cast::<Value>(), len(*tuple)) }
}

/// Reads an item, panicking only for a caller's violated bounds precondition.
#[inline]
pub fn item(tuple: Gc<Tuple>, index: usize) -> Value {
    item_at(tuple, index).expect("tuple item index out of bounds")
}

/// Reads an inline item or returns None past the end.
#[inline]
pub fn item_at(tuple: Gc<Tuple>, index: usize) -> Option<Value> {
    if index >= len(tuple) {
        return None;
    }
    // SAFETY: the only bounds check above covers the immutable inline payload.
    Some(unsafe { tuple.as_ptr().add(1).cast::<Value>().add(index).read() })
}

/// Gets an item or immutable sliced tuple.
pub fn getitem(rt: &mut Rt, tuple: Gc<Tuple>, key: Value) -> PyResult<Value> {
    if key.is_int() {
        return match list::small_index(key, len(tuple)) {
            Some(index) => Ok(item(tuple, index)),
            None => Err(rt.raise(Exc::IndexError, "tuple index out of range")),
        };
    }
    if let Some(key) = Gc::<Slice>::downcast(key) {
        let (start, _, step, count) = slice::resolve(rt, key, len(tuple))?;
        if count == 0 {
            return Ok(rt.shared.get_mut().consts.empty_tuple);
        }
        if count == len(tuple) && step == 1 && tuple.ty() == rt.ty(BuiltinType::Tuple) {
            return Ok(tuple.value(rt));
        }
        let out = allocate_exact(rt, count)?;
        let mut source = start;
        for index in 0..count {
            store(rt, out, index, item(tuple, source as usize));
            source = source.wrapping_add(step);
        }
        return Ok(out.value(rt));
    }
    let index = list::subscript(rt, key, "tuple")?;
    let index = list::normal_index(index, len(tuple))
        .ok_or_else(|| rt.raise(Exc::IndexError, "tuple index out of range"))?;
    Ok(item(tuple, index))
}

/// Tests membership, using identity before Python equality.
pub fn contains(rt: &mut Rt, tuple: Gc<Tuple>, value: Value) -> PyResult<bool> {
    for index in 0..len(tuple) {
        if compare::eq(rt, item(tuple, index), value)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Creates a tuple iterator.
pub fn iter(rt: &mut Rt, tuple: Gc<Tuple>) -> PyResult<Value> {
    let ty = rt.ty(BuiltinType::TupleIterator);
    let sequence = tuple.value(rt);
    seqiter::new(rt, ty, sequence)
}

/// Renders the tuple with a recursion guard and singleton trailing comma.
pub fn repr(rt: &mut Rt, tuple: Gc<Tuple>) -> PyResult<Value> {
    if let Some(result) = rt.repr_guard(tuple.value(rt), |rt| {
        let mut points = vec![u32::from(b'(')];
        for index in 0..len(tuple) {
            if index != 0 {
                points.extend([u32::from(b','), u32::from(b' ')]);
            }
            let text = repr::repr(rt, item(tuple, index))?;
            points.extend(string::code_points(
                Gc::<Str>::downcast(text).expect("repr string"),
            ));
        }
        if len(tuple) == 1 {
            points.push(u32::from(b','));
        }
        points.push(u32::from(b')'));
        string::from_code_points(rt, &points)
    })? {
        return Ok(result);
    }
    string::from_str(rt, "(...)")
}

/// Performs lexicographic comparison while preserving rich-comparison return values.
pub fn compare(rt: &mut Rt, a: Gc<Tuple>, b: Gc<Tuple>, op: RichOp) -> PyResult<Value> {
    let count = len(a).min(len(b));
    for index in 0..count {
        let (x, y) = (item(a, index), item(b, index));
        if !compare::eq(rt, x, y)? {
            return match op {
                RichOp::Eq => Ok(Value::FALSE),
                RichOp::Ne => Ok(Value::TRUE),
                _ => compare::rich_compare(rt, x, y, op),
            };
        }
    }
    Ok(Value::from_bool(op.holds(len(a).cmp(&len(b)))))
}

/// Concatenates tuples, retaining exact operands when the other tuple is empty.
pub fn concat(rt: &mut Rt, a: Gc<Tuple>, b: Gc<Tuple>) -> PyResult<Value> {
    if len(a) == 0 && b.ty() == rt.ty(BuiltinType::Tuple) {
        return Ok(b.value(rt));
    }
    if len(b) == 0 && a.ty() == rt.ty(BuiltinType::Tuple) {
        return Ok(a.value(rt));
    }
    let count = len(a)
        .checked_add(len(b))
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    let out = allocate_exact(rt, count)?;
    for index in 0..len(a) {
        store(rt, out, index, item(a, index));
    }
    for index in 0..len(b) {
        store(rt, out, len(a) + index, item(b, index));
    }
    Ok(out.value(rt))
}

/// Computes CPython's 64-bit xxHash-derived tuple hash without caching callback results.
pub fn hash(rt: &mut Rt, tuple: Gc<Tuple>) -> PyResult<i64> {
    let mut accumulator = HASH_SEED;
    for index in 0..len(tuple) {
        let lane = hashing::hash(rt, item(tuple, index))?;
        accumulator = hash_lane(accumulator, lane);
    }
    Ok(hash_finish(accumulator, len(tuple)))
}

/// The hash of a 2-tuple whose items hash to `first` and `second` (a mapping item).
pub(crate) const fn pair_hash(first: i64, second: i64) -> i64 {
    hash_finish(hash_lane(hash_lane(HASH_SEED, first), second), 2)
}

const HASH_SEED: u64 = 2_870_177_450_012_600_261;

/// Folds one item hash into the tuple hash accumulator.
const fn hash_lane(accumulator: u64, lane: i64) -> u64 {
    const P1: u64 = 11_400_714_785_074_694_791;
    const P2: u64 = 14_029_467_366_897_019_727;
    accumulator
        .wrapping_add((lane as u64).wrapping_mul(P2))
        .rotate_left(31)
        .wrapping_mul(P1)
}

/// The tuple hash of `count` items from the accumulator.
const fn hash_finish(accumulator: u64, count: usize) -> i64 {
    let accumulator = accumulator.wrapping_add((count as u64) ^ (HASH_SEED ^ 0x0035_d373));
    if accumulator == u64::MAX {
        1_546_275_796
    } else {
        accumulator as i64
    }
}

fn receiver(value: Value) -> Gc<Tuple> {
    Gc::downcast(value).expect("tuple descriptor receiver")
}
fn length_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, len(receiver(this)) as i64)
}
fn repr_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    repr(rt, receiver(this))
}
fn getnewargs_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = if this.is_tuple() {
        this
    } else {
        let tuple = receiver(this);
        from_slice(rt, as_slice(&tuple))?
    };
    from_slice(rt, &[value])
}
fn iter_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    iter(rt, receiver(this))
}
fn hash_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = hash(rt, receiver(this))?;
    int::from_i64(rt, value)
}
fn getitem_method(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    getitem(rt, receiver(this), key)
}
fn contains_method(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    contains(rt, receiver(this), value).map(Value::from_bool)
}
fn add_method(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let Some(other) = Gc::<Tuple>::downcast(other) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "can only concatenate tuple (not \"{}\") to tuple",
                rt.type_name(other)
            ),
        ));
    };
    concat(rt, receiver(this), other)
}
fn mul_method(rt: &mut Rt, this: Value, count: Value) -> PyResult<Value> {
    let count = number::index_isize(rt, count, Some(Exc::OverflowError))?;
    let tuple = receiver(this);
    if count <= 0 || len(tuple) == 0 {
        return Ok(rt.shared.get_mut().consts.empty_tuple);
    }
    if count == 1 && tuple.ty() == rt.ty(BuiltinType::Tuple) {
        return Ok(this);
    }
    let length = len(tuple)
        .checked_mul(count as usize)
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    let out = allocate_exact(rt, length)?;
    for index in 0..length {
        store(rt, out, index, item(tuple, index % len(tuple)));
    }
    Ok(out.value(rt))
}
fn count_method(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let tuple = receiver(this);
    let mut count = 0;
    for index in 0..len(tuple) {
        if compare::eq(rt, item(tuple, index), value)? {
            count += 1;
        }
    }
    int::from_i64(rt, count)
}
fn index_method(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (start, stop) = list::search_bounds(rt, args)?;
    let tuple = receiver(this);
    let length = len(tuple) as isize;
    let start = if start < 0 {
        start.saturating_add(length).max(0)
    } else {
        start
    } as usize;
    let stop = if stop < 0 {
        stop.saturating_add(length).max(0)
    } else {
        stop
    }
    .min(length) as usize;
    for index in start..stop {
        if compare::eq(rt, item(tuple, index), args[0])? {
            return int::from_i64(rt, index as i64);
        }
    }
    Err(rt.raise(Exc::ValueError, "tuple.index(x): x not in tuple"))
}
fn new_method(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("tuple class");
    let keyword_count = Gc::<Tuple>::downcast(names).map_or(0, len);
    let base = rt.ty(BuiltinType::Tuple);
    if typeops::instantiation_disallowed(rt, class) {
        return Err(typeops::cannot_create(rt, class));
    }
    if class != base
        && !class.has_flags(TypeFlags::HEAP_TYPE)
        && class.slot(Slot::New) != base.slot(Slot::New)
    {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "tuple.__new__({}) is not safe, use {}.__new__()",
                class.display_name(),
                class.display_name()
            ),
        ));
    }
    if keyword_count != 0 && (class == base || class.slot(Slot::Init) == base.slot(Slot::Init)) {
        return Err(rt.raise(Exc::TypeError, "tuple() takes no keyword arguments"));
    }
    let args = &args[..args.len() - keyword_count];
    if args.len() > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("tuple expected at most 1 argument, got {}", args.len()),
        ));
    }
    if class == rt.ty(BuiltinType::Tuple) {
        if args.is_empty() {
            return Ok(rt.shared.get_mut().consts.empty_tuple);
        }
        if let Some(tuple) = Gc::<Tuple>::exact(args[0]) {
            return Ok(tuple.value(rt));
        }
    }
    let values = list::empty(rt)?;
    if let Some(&iterable) = args.first() {
        list::extend(rt, values, iterable)?;
    }
    if list::len(values) == 0 && class == rt.ty(BuiltinType::Tuple) {
        return Ok(rt.shared.get_mut().consts.empty_tuple);
    }
    let out = allocate(rt, class, list::len(values))?;
    for index in 0..list::len(values) {
        store(
            rt,
            out,
            index,
            list::item_at(values, index).expect("saved list item"),
        );
    }
    Ok(out.value(rt))
}
macro_rules! comparisons {
    ($($function:ident: $op:ident),*) => { $(fn $function(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
        let Some(other) = Gc::<Tuple>::downcast(other) else { return Ok(Value::NOT_IMPLEMENTED); };
        compare(rt, receiver(this), other, RichOp::$op)
    })* };
}
comparisons!(eq_method: Eq, ne_method: Ne, lt_method: Lt, le_method: Le, gt_method: Gt, ge_method: Ge);
static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new_method)),
    MethodDef::method("__len__", NativeFn::NoArgs(length_method)),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr_method)),
    MethodDef::method("__getnewargs__", NativeFn::NoArgs(getnewargs_method)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iter_method)),
    MethodDef::method("__hash__", NativeFn::NoArgs(hash_method)),
    MethodDef::method("__getitem__", NativeFn::OneArg(getitem_method)),
    MethodDef::method("__contains__", NativeFn::OneArg(contains_method)),
    MethodDef::method("__add__", NativeFn::OneArg(add_method)).as_sequence_slot(),
    MethodDef::method("__mul__", NativeFn::OneArg(mul_method)).as_sequence_slot(),
    MethodDef::method("__rmul__", NativeFn::OneArg(mul_method)).as_sequence_slot(),
    MethodDef::method("__eq__", NativeFn::OneArg(eq_method)),
    MethodDef::method("__ne__", NativeFn::OneArg(ne_method)),
    MethodDef::method("__lt__", NativeFn::OneArg(lt_method)),
    MethodDef::method("__le__", NativeFn::OneArg(le_method)),
    MethodDef::method("__gt__", NativeFn::OneArg(gt_method)),
    MethodDef::method("__ge__", NativeFn::OneArg(ge_method)),
    MethodDef::method("count", NativeFn::OneArg(count_method)),
    MethodDef::method(
        "index",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: index_method,
        },
    )
    .as_intrinsic(crate::Intrinsic::SequenceIndex),
];
