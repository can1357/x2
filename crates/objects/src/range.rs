//! Arithmetic progressions with arbitrary-size integer bounds and nonmaterialising slices.
use core::hint::cold_path;

use abi::{GcHeader, ObjKind, Value};
use gc::Tracer;

use crate::compare::{self, RichOp};
use crate::container;
use crate::error::{ErrArg, Exc, PyResult};
use crate::hashing;
use crate::int;
use crate::layout::{Gc, HeapObject, ValueCell, header_type, object_of};
use crate::names::Slot;
use crate::number::{self, BinOp};
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::seqiter;
use crate::slice::{self, Slice};
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{InstanceLayout, MethodDef, NativeFn, Type};

const ZERO: Value = match Value::int(0) {
    Some(v) => v,
    None => unreachable!(),
};
const ONE: Value = match Value::int(1) {
    Some(v) => v,
    None => unreachable!(),
};

/// A range stores canonical exact integer endpoints, step and arbitrary-size length.
#[repr(C)]
pub struct Range {
    header: GcHeader,
    start: ValueCell,
    stop: ValueCell,
    step: ValueCell,
    length: ValueCell,
}
// SAFETY: header first, all-zero cells valid, all object references traced.
unsafe impl HeapObject for Range {
    const KIND: ObjKind = ObjKind::Range;
    fn trace(&self, tracer: &mut Tracer) {
        tracer.values(&[
            self.start.get(),
            self.stop.get(),
            self.step.get(),
            self.length.get(),
        ]);
    }
}

/// A range iterator retaining only the current integer, step and remaining item count.
#[repr(C)]
pub struct RangeIter {
    header: GcHeader,
    current: ValueCell,
    step: ValueCell,
    remaining: ValueCell,
}
// SAFETY: header first, zero-valid cells, every reference traced.
unsafe impl HeapObject for RangeIter {
    const KIND: ObjKind = ObjKind::RangeIter;
    fn trace(&self, tracer: &mut Tracer) {
        tracer.values(&[self.current.get(), self.step.get(), self.remaining.get()]);
    }
}

impl RangeIter {
    /// Byte offset of the current value, for machine code (the baseline tier).
    pub const CURRENT_OFFSET: usize = core::mem::offset_of!(Self, current);
    /// Byte offset of the step, for machine code (the baseline tier).
    pub const STEP_OFFSET: usize = core::mem::offset_of!(Self, step);
    /// Byte offset of the remaining count, for machine code (the baseline tier).
    pub const REMAINING_OFFSET: usize = core::mem::offset_of!(Self, remaining);
}

/// Registers range and both range iterator namespaces.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<Range>();
    rt.register_kind::<RangeIter>();
    rt.set_builtin_layout(
        BuiltinType::Range,
        InstanceLayout {
            basic_size: size_of::<Range>() as u32,
            ..InstanceLayout::family(ObjKind::Range)
        },
    );
    rt.set_builtin_methods(BuiltinType::Range, METHODS);
    for id in [BuiltinType::RangeIterator, BuiltinType::LongRangeIterator] {
        rt.set_builtin_layout(
            id,
            InstanceLayout {
                basic_size: size_of::<RangeIter>() as u32,
                ..InstanceLayout::family(ObjKind::RangeIter)
            },
        );
        rt.set_builtin_methods(id, ITER_METHODS);
    }
    Ok(())
}

fn arithmetic(rt: &mut Rt, op: BinOp, a: Value, b: Value) -> PyResult<Value> {
    number::binary_op(rt, op, a, b)
}

/// [`range_length`] for immediate parts whose length is an immediate int (the common
/// `range(n)`), computed without allocating; `None` otherwise.
const fn small_length(start: Value, stop: Value, step: Value) -> Option<Value> {
    if !(start.is_int() && stop.is_int() && step.is_int()) {
        return None;
    }
    // Immediate ints have 47 bits, so differences fit an i64 (no 128-bit division).
    let (start, stop, step) = (start.as_int(), stop.as_int(), step.as_int());
    let length = if step > 0 && start < stop {
        (stop - start - 1) / step + 1
    } else if step < 0 && start > stop {
        (start - stop - 1) / -step + 1
    } else {
        0
    };
    Value::int(length)
}

fn range_length(rt: &mut Rt, start: Value, stop: Value, step: Value) -> PyResult<Value> {
    let negative = int::is_negative(step);
    if !compare::compare_bool(
        rt,
        start,
        stop,
        if negative { RichOp::Gt } else { RichOp::Lt },
    )? {
        return Ok(ZERO);
    }
    let distance = if negative {
        arithmetic(rt, BinOp::Sub, start, stop)?
    } else {
        arithmetic(rt, BinOp::Sub, stop, start)?
    };
    let distance = arithmetic(rt, BinOp::Sub, distance, ONE)?;
    let stride = if negative {
        arithmetic(rt, BinOp::Sub, ZERO, step)?
    } else {
        step
    };
    let quotient = arithmetic(rt, BinOp::FloorDiv, distance, stride)?;
    arithmetic(rt, BinOp::Add, quotient, ONE)
}

/// Constructs a range, applying the integer index protocol to each supplied part.
pub fn new(rt: &mut Rt, start: Value, stop: Value, step: Value) -> PyResult<Value> {
    // Immediate ints are their own index and compare by bits.
    let immediate = start.is_int() && stop.is_int() && step.is_int();
    let (start, stop, step) = if immediate {
        (start, stop, step)
    } else {
        (
            number::index(rt, start)?,
            number::index(rt, stop)?,
            number::index(rt, step)?,
        )
    };
    let zero_step = if immediate {
        step == ZERO
    } else {
        compare::eq(rt, step, ZERO)?
    };
    if zero_step {
        return Err(rt.raise(Exc::ValueError, "range() arg 3 must not be zero"));
    }
    let length = match small_length(start, stop, step) {
        Some(length) => length,
        None => range_length(rt, start, stop, step)?,
    };
    let ty = rt.ty(BuiltinType::Range);
    // SAFETY: the four fields are all the traced content and are initialized before any
    // safepoint. The new range is still young while writing them.
    let range: Gc<Range> = unsafe { rt.alloc_uninit(ty, size_of::<Range>())? };
    let fields = range.as_ptr();
    // SAFETY: the allocation is fresh and each field is written before it can be read.
    unsafe {
        (&raw mut (*fields).start).write(ValueCell::new(start));
        (&raw mut (*fields).stop).write(ValueCell::new(stop));
        (&raw mut (*fields).step).write(ValueCell::new(step));
        (&raw mut (*fields).length).write(ValueCell::new(length));
    }
    Ok(range.value(rt))
}

/// Counts values with bit `bit` set without iterating, if all items have magnitude below
/// `2**item_bits`. The latter proves the omitted comprehension element never needs a bigint.
pub fn count_bit(range: Gc<Range>, bit: u32, item_bits: u32) -> Option<Value> {
    debug_assert!(bit < 46 && item_bits <= 46);
    let length = range.length.get();
    let start = range.start.get();
    let step = range.step.get();
    if !(length.is_int() && start.is_int() && step.is_int()) {
        return None;
    }
    let (n, start, step) = (length.as_int(), start.as_int(), step.as_int());
    if n == 0 {
        return Some(ZERO);
    }
    let last = start.checked_add((n - 1).checked_mul(step)?)?;
    if start.unsigned_abs().max(last.unsigned_abs()) >= 1 << item_bits
        || Value::int(last + step).is_none()
    {
        return None;
    }
    // Remove the invariant low bits of the progression. If the selected bit is among
    // them, all items have the same predicate; otherwise the reduced stride is odd.
    let shift = step.trailing_zeros();
    if shift > bit {
        return Some(if (start >> bit) & 1 == 0 {
            ZERO
        } else {
            length
        });
    }
    let bit = bit - shift;
    let half = 1_i64 << bit;
    let period_mask = 2 * half - 1;
    let stride = (step >> shift) & period_mask;
    let first = start >> shift;
    let first = if stride == 1 {
        first
    } else if stride == period_mask {
        first - (n - 1)
    } else {
        // Other odd strides still visit each residue once per full period.
        return if n & period_mask == 0 {
            Value::int(n / 2)
        } else {
            None
        };
    };
    // An ascending unit stride modulo 2*half sees `half` set bits per period.
    // The signed prefix also works for negative starts (arithmetic right shift).
    let prefix = |v: i64| ((v >> (bit + 1)) << bit) + ((v & period_mask) - half).max(0);
    Value::int(prefix(first + n) - prefix(first))
}

fn at(rt: &mut Rt, range: Gc<Range>, index: Value) -> PyResult<Value> {
    let offset = arithmetic(rt, BinOp::Mul, index, range.step.get())?;
    arithmetic(rt, BinOp::Add, range.start.get(), offset)
}

/// Gets a range element or computes a sliced range without materialising any items.
pub fn getitem(rt: &mut Rt, range: Gc<Range>, key: Value) -> PyResult<Value> {
    if let Some(slice) = Gc::<Slice>::downcast(key) {
        let (start, stop, step) = slice::indices_values(rt, slice, range.length.get())?;
        let start = at(rt, range, start)?;
        let stop = at(rt, range, stop)?;
        let step = arithmetic(rt, BinOp::Mul, range.step.get(), step)?;
        return new(rt, start, stop, step);
    }
    if !key.is_int_or_bool() && !key.is_bigint() && rt.type_of(key).slot(Slot::Index).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "range indices must be integers or slices, not {}",
                rt.type_name(key)
            ),
        ));
    }
    let mut index = number::index(rt, key)?;
    if int::is_negative(index) {
        index = arithmetic(rt, BinOp::Add, index, range.length.get())?;
    }
    if int::is_negative(index) || !compare::compare_bool(rt, index, range.length.get(), RichOp::Lt)?
    {
        return Err(rt.raise(Exc::IndexError, "range object index out of range"));
    }
    at(rt, range, index)
}

fn integer_index(rt: &mut Rt, range: Gc<Range>, item: Value) -> PyResult<Option<Value>> {
    let negative = int::is_negative(range.step.get());
    let in_bounds = if negative {
        compare::compare_bool(rt, item, range.start.get(), RichOp::Le)?
            && compare::compare_bool(rt, item, range.stop.get(), RichOp::Gt)?
    } else {
        compare::compare_bool(rt, item, range.start.get(), RichOp::Ge)?
            && compare::compare_bool(rt, item, range.stop.get(), RichOp::Lt)?
    };
    if !in_bounds {
        return Ok(None);
    }
    let difference = arithmetic(rt, BinOp::Sub, item, range.start.get())?;
    let remainder = arithmetic(rt, BinOp::Mod, difference, range.step.get())?;
    if !compare::eq(rt, remainder, ZERO)? {
        return Ok(None);
    }
    arithmetic(rt, BinOp::FloorDiv, difference, range.step.get()).map(Some)
}

/// Tests integers arithmetically and all other values through element equality.
pub fn contains(rt: &mut Rt, range: Gc<Range>, item: Value) -> PyResult<bool> {
    if item.is_int_or_bool() || item.is_bigint() {
        return Ok(integer_index(rt, range, item)?.is_some());
    }
    let iterator = iter(rt, range)?;
    while let Some(value) = container::next(rt, iterator)? {
        if compare::eq(rt, value, item)? {
            return Ok(true);
        }
    }
    Ok(false)
}

enum Direction {
    Forward,
    Reverse,
}

fn iterator_type(rt: &Rt, range: Gc<Range>, direction: Direction) -> Gc<Type> {
    let fast = match (
        int::to_i64(range.start.get()),
        int::to_i64(range.stop.get()),
        int::to_i64(range.step.get()),
        int::to_i64(range.length.get()),
    ) {
        (Some(start), Some(stop), Some(step), Some(length)) => match direction {
            Direction::Forward => {
                length == 0
                    || if step > 0 {
                        stop as i128 <= i64::MAX as i128 - (step as i128 - 1)
                    } else {
                        stop as i128 >= i64::MIN as i128 + (-1 - step as i128)
                    }
            }
            Direction::Reverse => step != i64::MIN && start.checked_sub(step).is_some(),
        },
        _ => false,
    };
    rt.ty(if fast {
        BuiltinType::RangeIterator
    } else {
        BuiltinType::LongRangeIterator
    })
}

fn make_iter(
    rt: &mut Rt,
    ty: Gc<Type>,
    start: Value,
    step: Value,
    length: Value,
) -> PyResult<Value> {
    // SAFETY: the three fields, all the content there is, are written below before anything
    // can allocate.
    let iterator: Gc<RangeIter> = unsafe { rt.alloc_uninit(ty, size_of::<RangeIter>())? };
    let fields = iterator.as_ptr();
    // SAFETY: fresh object; its fields are written in place without reading the old bytes.
    unsafe {
        (&raw mut (*fields).current).write(ValueCell::new(start));
        (&raw mut (*fields).step).write(ValueCell::new(step));
        (&raw mut (*fields).remaining).write(ValueCell::new(length));
    }
    // No safepoint between allocation and initialization: the iterator is still young.
    Ok(iterator.value(rt))
}

/// A fresh exhausted `range_iterator` (current 0, step 1, nothing remaining): what a trace's
/// virtual range iterator is materialised from, its stores then setting the current value
/// and the remaining count.
pub fn exhausted_iter(rt: &mut Rt) -> PyResult<Value> {
    let ty = rt.ty(BuiltinType::RangeIterator);
    make_iter(rt, ty, ZERO, ONE, ZERO)
}

/// `iter(range(start, stop, step))` of immediate ints with a nonzero step, made without the
/// range: the `range_iterator` (`None` for any other parts, nothing allocated).
pub fn iter_small(rt: &mut Rt, start: Value, stop: Value, step: Value) -> Option<PyResult<Value>> {
    if step == ZERO {
        return None;
    }
    let length = small_length(start, stop, step)?;
    // Immediate parts fit an `i64` with room for a step: the fast iterator type.
    let ty = rt.ty(BuiltinType::RangeIterator);
    Some(make_iter(rt, ty, start, step, length))
}

/// Creates an iterator whose arithmetic stays immediate while its values fit.
pub fn iter(rt: &mut Rt, range: Gc<Range>) -> PyResult<Value> {
    let ty = iterator_type(rt, range, Direction::Forward);
    make_iter(
        rt,
        ty,
        range.start.get(),
        range.step.get(),
        range.length.get(),
    )
}

/// Whether this exact `range_iterator` can advance entirely with immediate integer state.
#[inline]
pub fn is_small_iterator(iterator: Gc<RangeIter>) -> bool {
    small_state(iterator).is_some()
}

/// The exact `range_iterator` behind `value`, recognised by its type alone (no other family
/// has that type, so the family is not tested).
#[inline(always)]
pub fn exact_iterator(value: Value) -> Option<Gc<RangeIter>> {
    let object = object_of(value)?;
    (header_type(object).builtin.get() == Some(BuiltinType::RangeIterator))
        // SAFETY: only `RangeIter` objects have the `range_iterator` type, which cannot be
        // subclassed or assigned to `__class__` of another family.
        .then(|| unsafe { Gc::from_header(object) })
}

/// Attempts allocation-free range advancement; None means a miss with no state change.
///
/// Some(None) means exhaustion: an exact `range_iterator` with nothing remaining, whatever
/// its current value. Some(Some(value)) advances and returns that integer.
#[inline(always)]
pub fn try_next_small(iterator: Gc<RangeIter>) -> Option<Option<Value>> {
    if iterator.ty().builtin.get() != Some(BuiltinType::RangeIterator) {
        cold_path();
        return None;
    }
    let remaining = iterator.remaining.get().to_bits() ^ INT_BITS;
    if remaining == 0 {
        // Once per loop.
        cold_path();
        return Some(None);
    }
    let current = iterator.current.get();
    let step = iterator.step.get();
    if !immediate_state(current, step, remaining) {
        return None;
    }
    let next = current.int_add(step)?;
    iterator.current.set_immediate(next);
    // A positive immediate count: decrementing its bits decrements the int.
    iterator
        .remaining
        .set_immediate(Value::from_bits((remaining - 1) ^ INT_BITS));
    Some(Some(current))
}

/// The bits of an immediate int with payload 0: XOR with an immediate int's bits leaves only
/// its 47-bit payload.
const INT_BITS: u64 = ZERO.to_bits();

/// Whether `current`, `step` and `remaining` (bits XOR [`INT_BITS`]) are immediate ints, in
/// one test: an int's bits above the payload (47 and up) equal [`INT_BITS`]'s. The remaining
/// count is never negative (creation, `__setstate__` and every step keep it at least 0).
#[inline(always)]
const fn immediate_state(current: Value, step: Value, remaining: u64) -> bool {
    ((current.to_bits() ^ INT_BITS) | (step.to_bits() ^ INT_BITS) | remaining) >> 47 == 0
}

/// An allocation-free range step prepared without advancing its iterator.
pub struct SmallStep {
    iterator: Gc<RangeIter>,
    current: Value,
    remaining: Value,
    next: Value,
}

impl SmallStep {
    /// Prepares the following step of the same iterator without changing its state.
    ///
    /// The steps must be committed in order; `None` means the following step would miss.
    #[inline]
    pub fn following(&self) -> Option<Self> {
        let remaining = if self.remaining == ZERO {
            ZERO
        } else {
            self.remaining
                .int_sub(ONE)
                .expect("positive immediate remaining count")
        };
        let current = self.next;
        let next = if remaining == ZERO {
            current
        } else {
            current.int_add(self.iterator.step.get())?
        };
        Some(Self {
            iterator: self.iterator,
            current,
            remaining,
            next,
        })
    }

    /// Commits the step and returns its item, or `None` on exhaustion.
    ///
    /// The iterator must be in the state assumed when this step was prepared.
    #[inline]
    pub fn advance(self) -> Option<Value> {
        if self.remaining == ZERO {
            return None;
        }
        self.iterator.current.set_immediate(self.next);
        self.iterator.remaining.set_immediate(
            self.remaining
                .int_sub(ONE)
                .expect("positive immediate remaining count"),
        );
        Some(self.current)
    }
}

/// Prepares the next immediate range step, or misses without changing the iterator.
///
/// A caller stepping several range iterators together can guard all of them before committing
/// any step. The caller must keep each iterator alive until its step is committed or discarded.
#[inline]
pub fn prepare_small_step(iterator: Gc<RangeIter>) -> Option<SmallStep> {
    let (current, remaining, next) = small_state(iterator)?;
    Some(SmallStep {
        iterator,
        current,
        remaining,
        next,
    })
}

#[inline]
fn small_state(iterator: Gc<RangeIter>) -> Option<(Value, Value, Value)> {
    if iterator.ty().builtin.get() != Some(BuiltinType::RangeIterator) {
        return None;
    }
    let current = iterator.current.get();
    let step = iterator.step.get();
    let remaining = iterator.remaining.get();
    if !immediate_state(current, step, remaining.to_bits() ^ INT_BITS) {
        return None;
    }
    let next = if remaining == ZERO {
        current
    } else {
        current.int_add(step)?
    };
    Some((current, remaining, next))
}

/// Produces the next range integer, with a no-allocation immediate integer fast path.
pub fn iter_next(rt: &mut Rt, iterator: Gc<RangeIter>) -> PyResult<Option<Value>> {
    if let Some(result) = try_next_small(iterator) {
        return Ok(result);
    }
    let remaining = iterator.remaining.get();
    if remaining == ZERO {
        return Ok(None);
    }
    let current = iterator.current.get();
    let step = iterator.step.get();
    let next_remaining = if remaining.is_int() {
        remaining
            .int_sub(ONE)
            .expect("positive immediate remaining count")
    } else {
        arithmetic(rt, BinOp::Sub, remaining, ONE)?
    };
    let next = if current.is_int() && step.is_int() {
        match current.int_add(step) {
            Some(value) => value,
            None => arithmetic(rt, BinOp::Add, current, step)?,
        }
    } else {
        arithmetic(rt, BinOp::Add, current, step)?
    };
    iterator.remaining.set(rt, iterator, next_remaining);
    iterator.current.set(rt, iterator, next);
    Ok(Some(current))
}

fn receiver(value: Value) -> Gc<Range> {
    Gc::downcast(value).expect("range descriptor receiver")
}
fn start_get(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(receiver(this).start.get())
}
fn stop_get(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(receiver(this).stop.get())
}
fn step_get(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(receiver(this).step.get())
}
fn new_method(rt: &mut Rt, _class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if !names.is_none() && Gc::<Tuple>::downcast(names).is_some_and(|t| tuple::len(t) != 0) {
        return Err(rt.raise(Exc::TypeError, "range() takes no keyword arguments"));
    }
    if args.is_empty() {
        return Err(rt.raise(Exc::TypeError, "range expected at least 1 argument, got 0"));
    }
    if args.len() > 3 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("range expected at most 3 arguments, got {}", args.len()),
        ));
    }
    match args {
        [stop] => new(rt, ZERO, *stop, ONE),
        [start, stop] => new(rt, *start, *stop, ONE),
        [start, stop, step] => new(rt, *start, *stop, *step),
        _ => unreachable!("range arity checked"),
    }
}
fn length_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let length = receiver(this).length.get();
    if int::to_i64(length).is_none() {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        ));
    }
    Ok(length)
}
fn bool_method(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(receiver(this).length.get() != ZERO))
}
fn repr_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let range = receiver(this);
    let start = int::repr(rt, range.start.get())?;
    let start = Gc::<Str>::downcast(start)
        .expect("integer repr")
        .to_string();
    let stop = int::repr(rt, range.stop.get())?;
    let stop = Gc::<Str>::downcast(stop).expect("integer repr").to_string();
    let text = if range.step.get() == ONE {
        format!("range({start}, {stop})")
    } else {
        let step = int::repr(rt, range.step.get())?;
        let step = Gc::<Str>::downcast(step).expect("integer repr").to_string();
        format!("range({start}, {stop}, {step})")
    };
    string::from_str(rt, &text)
}
fn getitem_method(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    getitem(rt, receiver(this), key)
}
fn contains_method(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    contains(rt, receiver(this), item).map(Value::from_bool)
}
fn iter_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    iter(rt, receiver(this))
}
fn reversed_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let range = receiver(this);
    let last = arithmetic(rt, BinOp::Sub, range.length.get(), ONE)?;
    let start = at(rt, range, last)?;
    let step = arithmetic(rt, BinOp::Sub, ZERO, range.step.get())?;
    let ty = iterator_type(rt, range, Direction::Reverse);
    make_iter(rt, ty, start, step, range.length.get())
}
fn equal(rt: &mut Rt, a: Gc<Range>, b: Gc<Range>) -> PyResult<bool> {
    if !compare::eq(rt, a.length.get(), b.length.get())? {
        return Ok(false);
    }
    if a.length.get() == ZERO {
        return Ok(true);
    }
    if !compare::eq(rt, a.start.get(), b.start.get())? {
        return Ok(false);
    }
    if a.length.get() == ONE {
        return Ok(true);
    }
    compare::eq(rt, a.step.get(), b.step.get())
}
fn eq_method(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let Some(other) = Gc::<Range>::downcast(other) else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    equal(rt, receiver(this), other).map(Value::from_bool)
}
fn ne_method(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let Some(other) = Gc::<Range>::downcast(other) else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    equal(rt, receiver(this), other).map(|value| Value::from_bool(!value))
}
const fn ordering_method(_rt: &mut Rt, _this: Value, _other: Value) -> PyResult<Value> {
    Ok(Value::NOT_IMPLEMENTED)
}
fn hash_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let range = receiver(this);
    let empty = range.length.get() == ZERO;
    let one = range.length.get() == ONE;
    let parts = [
        range.length.get(),
        if empty {
            Value::NONE
        } else {
            range.start.get()
        },
        if empty || one {
            Value::NONE
        } else {
            range.step.get()
        },
    ];
    let tuple = tuple::from_slice(rt, &parts)?;
    let hash = hashing::hash(rt, tuple)?;
    int::from_i64(rt, hash)
}
fn count_method(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    let range = receiver(this);
    if item.is_int_or_bool() || item.is_bigint() {
        let contains = integer_index(rt, range, item)?.is_some();
        return Ok(if contains { ONE } else { ZERO });
    }
    let iterator = iter(rt, range)?;
    let mut count = ZERO;
    while let Some(value) = container::next(rt, iterator)? {
        if compare::eq(rt, value, item)? {
            count = arithmetic(rt, BinOp::Add, count, ONE)?;
        }
    }
    Ok(count)
}
fn index_method(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    let range = receiver(this);
    if item.is_int_or_bool() || item.is_bigint() {
        if let Some(index) = integer_index(rt, range, item)? {
            return Ok(index);
        }
        return Err(rt.raise(Exc::ValueError, "range.index(x): x not in range"));
    }
    let iterator = iter(rt, range)?;
    let mut index = ZERO;
    while let Some(value) = container::next(rt, iterator)? {
        if compare::eq(rt, value, item)? {
            return Ok(index);
        }
        index = arithmetic(rt, BinOp::Add, index, ONE)?;
    }
    Err(rt.raise(Exc::ValueError, "sequence.index(x): x not in sequence"))
}
const fn iterator_self(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}
fn next_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let iterator = Gc::<RangeIter>::downcast(this).expect("range iterator receiver");
    iter_next(rt, iterator)?.ok_or_else(|| rt.raise(Exc::StopIteration, ErrArg::Empty))
}
fn hint_method(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Gc::<RangeIter>::downcast(this)
        .expect("range iterator receiver")
        .remaining
        .get())
}
fn reduce_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let range = receiver(this);
    let args = tuple::from_slice(rt, &[range.start.get(), range.stop.get(), range.step.get()])?;
    let class = range.ty().value(rt);
    tuple::from_slice(rt, &[class, args])
}

fn iterator_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let iterator = Gc::<RangeIter>::downcast(this).expect("range iterator receiver");
    let offset = arithmetic(
        rt,
        BinOp::Mul,
        iterator.remaining.get(),
        iterator.step.get(),
    )?;
    let stop = arithmetic(rt, BinOp::Add, iterator.current.get(), offset)?;
    let range = new(rt, iterator.current.get(), stop, iterator.step.get())?;
    let constructor = seqiter::pickle_builtin(rt, "iter")?;
    let args = tuple::from_slice(rt, &[range])?;
    tuple::from_slice(rt, &[constructor, args, Value::NONE])
}

fn iterator_setstate(rt: &mut Rt, this: Value, state: Value) -> PyResult<Value> {
    let iterator = Gc::<RangeIter>::downcast(this).expect("range iterator receiver");
    let mut state = if iterator.ty() == rt.ty(BuiltinType::LongRangeIterator) {
        if !state.is_int() && !state.is_bigint() {
            return Err(rt.raise(
                Exc::TypeError,
                format!("state must be an int, not {}", rt.type_name(state)),
            ));
        }
        state
    } else {
        let state = number::index(rt, state)?;
        if int::to_i64(state).is_none() {
            return Err(rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C long",
            ));
        }
        state
    };
    if int::is_negative(state) {
        state = ZERO;
    }
    if compare::compare_bool(rt, state, iterator.remaining.get(), RichOp::Gt)? {
        state = iterator.remaining.get();
    }
    let offset = arithmetic(rt, BinOp::Mul, state, iterator.step.get())?;
    let current = arithmetic(rt, BinOp::Add, iterator.current.get(), offset)?;
    let remaining = arithmetic(rt, BinOp::Sub, iterator.remaining.get(), state)?;
    iterator.current.set(rt, iterator, current);
    iterator.remaining.set(rt, iterator, remaining);
    Ok(Value::NONE)
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new_method)),
    MethodDef::getter("start", start_get).as_member(),
    MethodDef::getter("stop", stop_get).as_member(),
    MethodDef::getter("step", step_get).as_member(),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr_method)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(reduce_method)),
    MethodDef::method("__hash__", NativeFn::NoArgs(hash_method)),
    MethodDef::method("__len__", NativeFn::NoArgs(length_method)),
    MethodDef::method("__bool__", NativeFn::NoArgs(bool_method)),
    MethodDef::method("__getitem__", NativeFn::OneArg(getitem_method)),
    MethodDef::method("__contains__", NativeFn::OneArg(contains_method)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iter_method)),
    MethodDef::method("__reversed__", NativeFn::NoArgs(reversed_method)),
    MethodDef::method("__eq__", NativeFn::OneArg(eq_method)),
    MethodDef::method("__ne__", NativeFn::OneArg(ne_method)),
    MethodDef::method("__lt__", NativeFn::OneArg(ordering_method)),
    MethodDef::method("__le__", NativeFn::OneArg(ordering_method)),
    MethodDef::method("__gt__", NativeFn::OneArg(ordering_method)),
    MethodDef::method("__ge__", NativeFn::OneArg(ordering_method)),
    MethodDef::method("count", NativeFn::OneArg(count_method)),
    MethodDef::method("index", NativeFn::OneArg(index_method)),
];
static ITER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(seqiter::forbidden_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(next_method)),
    MethodDef::method("__length_hint__", NativeFn::NoArgs(hint_method)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(iterator_reduce)),
    MethodDef::method("__setstate__", NativeFn::OneArg(iterator_setstate)),
];
