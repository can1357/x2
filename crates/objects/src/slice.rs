//! Slice objects, arbitrary-size Python normalization and machine-sized sequence helpers.
use abi::{GcHeader, ObjKind, Value};
use gc::Tracer;

use crate::compare::{self, RichOp};
use crate::error::{Exc, PyResult};
use crate::hashing;
use crate::int;
use crate::layout::{Gc, HeapObject, ValueCell};
use crate::names::Slot;
use crate::number::{self, BinOp};
use crate::registry::BuiltinType;
use crate::repr;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{InstanceLayout, MethodDef, NativeFn};

const ZERO: Value = match Value::int(0) {
    Some(v) => v,
    None => unreachable!(),
};
const ONE: Value = match Value::int(1) {
    Some(v) => v,
    None => unreachable!(),
};
const NEG_ONE: Value = match Value::int(-1) {
    Some(v) => v,
    None => unreachable!(),
};

/// Three arbitrary Python values interpreted as bounds only when the slice is used.
#[repr(C)]
pub struct Slice {
    header: GcHeader,
    start: ValueCell,
    stop: ValueCell,
    step: ValueCell,
}
// SAFETY: header first, zero-valid value cells, all references traced.
unsafe impl HeapObject for Slice {
    const KIND: ObjKind = ObjKind::Slice;
    fn trace(&self, tracer: &mut Tracer) {
        tracer.values(&[self.start.get(), self.stop.get(), self.step.get()]);
    }
}

impl Slice {
    /// Byte offset of the start value, for the JIT.
    pub const START_OFFSET: usize = core::mem::offset_of!(Self, start);
    /// Byte offset of the stop value, for the JIT.
    pub const STOP_OFFSET: usize = core::mem::offset_of!(Self, stop);
    /// Byte offset of the step value, for the JIT.
    pub const STEP_OFFSET: usize = core::mem::offset_of!(Self, step);
}

/// Registers slice storage and methods.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<Slice>();
    rt.set_builtin_layout(
        BuiltinType::Slice,
        InstanceLayout {
            basic_size: size_of::<Slice>() as u32,
            ..InstanceLayout::family(ObjKind::Slice)
        },
    );
    rt.set_builtin_methods(BuiltinType::Slice, METHODS);
    Ok(())
}

/// Constructs a slice without converting its parts.
pub fn new(rt: &mut Rt, start: Value, stop: Value, step: Value) -> PyResult<Value> {
    let ty = rt.ty(BuiltinType::Slice);
    // SAFETY: the three traced cells, all the content there is, are written below before
    // anything can allocate.
    let result: Gc<Slice> = unsafe { rt.alloc_uninit(ty, size_of::<Slice>())? };
    let fields = result.as_ptr();
    // SAFETY: fresh object; the cells are written in place without reading the old bytes.
    unsafe {
        (&raw mut (*fields).start).write(ValueCell::new(start));
        (&raw mut (*fields).stop).write(ValueCell::new(stop));
        (&raw mut (*fields).step).write(ValueCell::new(step));
    }
    rt.barrier(result);
    Ok(result.value(rt))
}

/// The message of `slice.indices()` and range slicing for a bad part.
const INDICES_MESSAGE: &str = "slice indices must be integers or None or have an __index__ method";
/// The message of sequence subscription (CPython 3.15's `_PyEval_SliceIndex`).
const SUBSCRIPT_MESSAGE: &str = "slice indices must be integers or have an __index__ method";

fn bound(rt: &mut Rt, value: Value, message: &'static str) -> PyResult<Value> {
    if !value.is_int_or_bool()
        && !value.is_bigint()
        && rt.type_of(value).slot(Slot::Index).is_none()
    {
        return Err(rt.raise(Exc::TypeError, message));
    }
    number::index(rt, value)
}

/// One slice part as a clamped machine index, through its `__index__` unless it is an
/// immediate int.
fn part(rt: &mut Rt, value: Value) -> PyResult<isize> {
    if value.is_int() {
        return Ok(clamp_immediate(value));
    }
    Ok(clamped(bound(rt, value, SUBSCRIPT_MESSAGE)?))
}

/// Clamps an immediate integer without running any Python.
#[inline]
pub(crate) fn clamp_immediate(value: Value) -> isize {
    value.as_int().clamp(isize::MIN as i64, isize::MAX as i64) as isize
}

fn clamped(value: Value) -> isize {
    int::to_isize(value).unwrap_or_else(|| {
        if int::is_negative(value) {
            isize::MIN
        } else {
            isize::MAX
        }
    })
}

/// Converts slice parts to machine bounds, before consulting a mutable sequence length.
pub fn unpack(rt: &mut Rt, slice: Gc<Slice>) -> PyResult<(isize, isize, isize)> {
    unpack_parts(rt, slice.start.get(), slice.stop.get(), slice.step.get())
}

/// [`unpack`] for the parts of a slice that was never built: `a[start:stop:step]` with the
/// parts in registers (`None` for an omitted part).
///
/// Converts the step, then the start, then the stop, as `PySlice_Unpack` does.
pub fn unpack_parts(
    rt: &mut Rt,
    start: Value,
    stop: Value,
    step: Value,
) -> PyResult<(isize, isize, isize)> {
    let step = if step.is_none() {
        1
    } else {
        part(rt, step)?.max(-isize::MAX)
    };
    if step == 0 {
        return Err(rt.raise(Exc::ValueError, "slice step cannot be zero"));
    }
    let start = if start.is_none() {
        if step < 0 { isize::MAX } else { 0 }
    } else {
        part(rt, start)?
    };
    let stop = if stop.is_none() {
        if step < 0 { isize::MIN } else { isize::MAX }
    } else {
        part(rt, stop)?
    };
    Ok((start, stop, step))
}

/// Clamps machine bounds against a freshly read length and reports the selection size.
pub fn normalize(
    start: isize,
    stop: isize,
    step: isize,
    len: usize,
) -> (isize, isize, isize, usize) {
    let length = len as isize;
    let clamp = |value: isize| {
        let value = if value < 0 {
            value.saturating_add(length)
        } else {
            value
        };
        value.clamp(
            if step < 0 { -1 } else { 0 },
            if step < 0 { length - 1 } else { length },
        )
    };
    let start = clamp(start);
    let stop = clamp(stop);
    (start, stop, step, adjust(start, stop, step, len))
}

/// Resolves a slice for a machine-sized sequence, calling each part's index protocol.
pub fn resolve(
    rt: &mut Rt,
    slice: Gc<Slice>,
    len: usize,
) -> PyResult<(isize, isize, isize, usize)> {
    let (start, stop, step) = unpack(rt, slice)?;
    Ok(normalize(start, stop, step, len))
}

/// Counts selected elements of already-clamped bounds, without invoking Python.
pub const fn adjust(start: isize, stop: isize, step: isize, _len: usize) -> usize {
    // Word-sized unsigned division (no `i128` helper call): `abs_diff` and `unsigned_abs`
    // cannot overflow, and the branch conditions make the distance at least 1.
    if step < 0 && stop < start {
        (start.abs_diff(stop) - 1) / step.unsigned_abs() + 1
    } else if step > 0 && start < stop {
        (stop.abs_diff(start) - 1) / step.unsigned_abs() + 1
    } else {
        0
    }
}

/// Returns fully arbitrary-size normalized integer bounds for Python and range slicing.
pub fn indices_values(
    rt: &mut Rt,
    slice: Gc<Slice>,
    length: Value,
) -> PyResult<(Value, Value, Value)> {
    let length = number::index(rt, length)?;
    if int::is_negative(length) {
        return Err(rt.raise(Exc::ValueError, "length should not be negative"));
    }
    let step = if slice.step.get().is_none() {
        ONE
    } else {
        bound(rt, slice.step.get(), INDICES_MESSAGE)?
    };
    if compare::eq(rt, step, ZERO)? {
        return Err(rt.raise(Exc::ValueError, "slice step cannot be zero"));
    }
    let negative = int::is_negative(step);
    let lower = if negative { NEG_ONE } else { ZERO };
    let upper = if negative {
        number::binary_op(rt, BinOp::Sub, length, ONE)?
    } else {
        length
    };
    let convert = |rt: &mut Rt, part: Value, default: Value| -> PyResult<Value> {
        if part.is_none() {
            return Ok(default);
        }
        let mut value = bound(rt, part, INDICES_MESSAGE)?;
        if int::is_negative(value) {
            value = number::binary_op(rt, BinOp::Add, value, length)?;
        }
        if compare::compare_bool(rt, value, lower, RichOp::Lt)? {
            return Ok(lower);
        }
        if compare::compare_bool(rt, value, upper, RichOp::Gt)? {
            return Ok(upper);
        }
        Ok(value)
    };
    let start = convert(rt, slice.start.get(), if negative { upper } else { lower })?;
    let stop = convert(rt, slice.stop.get(), if negative { lower } else { upper })?;
    Ok((start, stop, step))
}

/// Normalizes slice indices, clamping only results that cannot fit the shared machine API.
pub fn indices(rt: &mut Rt, slice: Gc<Slice>, length: Value) -> PyResult<(isize, isize, isize)> {
    let (start, stop, step) = indices_values(rt, slice, length)?;
    Ok((clamped(start), clamped(stop), clamped(step)))
}

fn receiver(value: Value) -> Gc<Slice> {
    Gc::downcast(value).expect("slice descriptor receiver")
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
        return Err(rt.raise(Exc::TypeError, "slice() takes no keyword arguments"));
    }
    if args.is_empty() {
        return Err(rt.raise(Exc::TypeError, "slice expected at least 1 argument, got 0"));
    }
    if args.len() > 3 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("slice expected at most 3 arguments, got {}", args.len()),
        ));
    }
    match args {
        [stop] => new(rt, Value::NONE, *stop, Value::NONE),
        [start, stop] => new(rt, *start, *stop, Value::NONE),
        [start, stop, step] => new(rt, *start, *stop, *step),
        _ => unreachable!("checked slice arity"),
    }
}
fn indices_method(rt: &mut Rt, this: Value, length: Value) -> PyResult<Value> {
    let (start, stop, step) = indices_values(rt, receiver(this), length)?;
    tuple::from_slice(rt, &[start, stop, step])
}
fn repr_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let slice = receiver(this);
    let mut points: Vec<u32> = "slice(".bytes().map(u32::from).collect();
    for (index, value) in [slice.start.get(), slice.stop.get(), slice.step.get()]
        .into_iter()
        .enumerate()
    {
        if index != 0 {
            points.extend([u32::from(b','), u32::from(b' ')]);
        }
        let text = repr::repr(rt, value)?;
        points.extend(string::code_points(
            Gc::<Str>::downcast(text).expect("repr string"),
        ));
    }
    points.push(u32::from(b')'));
    string::from_code_points(rt, &points)
}
fn reduce_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let slice = receiver(this);
    let args = tuple::from_slice(rt, &[slice.start.get(), slice.stop.get(), slice.step.get()])?;
    let class = slice.ty().value(rt);
    tuple::from_slice(rt, &[class, args])
}
fn hash_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let slice = receiver(this);
    let mut accumulator = 2_870_177_450_012_600_261_u64;
    for value in [slice.start.get(), slice.stop.get(), slice.step.get()] {
        let lane = hashing::hash(rt, value)? as u64;
        accumulator = accumulator
            .wrapping_add(lane.wrapping_mul(14_029_467_366_897_019_727))
            .rotate_left(31)
            .wrapping_mul(11_400_714_785_074_694_791);
    }
    let hash = if accumulator == u64::MAX {
        1_546_275_796
    } else {
        accumulator as i64
    };
    int::from_i64(rt, hash)
}
fn comparison(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    let Some(other) = Gc::<Slice>::downcast(other) else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    let this = receiver(this);
    let left = tuple::from_slice(rt, &[this.start.get(), this.stop.get(), this.step.get()])?;
    let right = tuple::from_slice(rt, &[other.start.get(), other.stop.get(), other.step.get()])?;
    compare::rich_compare(rt, left, right, op)
}
macro_rules! comparisons { ($($name:ident: $op:ident),*) => { $(fn $name(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> { comparison(rt, this, other, RichOp::$op) })* }; }
comparisons!(eq_method: Eq, ne_method: Ne, lt_method: Lt, le_method: Le, gt_method: Gt, ge_method: Ge);
static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new_method)),
    MethodDef::getter("start", start_get).as_member(),
    MethodDef::getter("stop", stop_get).as_member(),
    MethodDef::getter("step", step_get).as_member(),
    MethodDef::method("indices", NativeFn::OneArg(indices_method)),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr_method)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(reduce_method)),
    MethodDef::method("__hash__", NativeFn::NoArgs(hash_method)),
    MethodDef::method("__eq__", NativeFn::OneArg(eq_method)),
    MethodDef::method("__ne__", NativeFn::OneArg(ne_method)),
    MethodDef::method("__lt__", NativeFn::OneArg(lt_method)),
    MethodDef::method("__le__", NativeFn::OneArg(le_method)),
    MethodDef::method("__gt__", NativeFn::OneArg(gt_method)),
    MethodDef::method("__ge__", NativeFn::OneArg(ge_method)),
];

/// The `start`, `stop` and `step` of a slice, unconverted.
pub fn parts(slice: Gc<Slice>) -> (Value, Value, Value) {
    (slice.start.get(), slice.stop.get(), slice.step.get())
}

#[cfg(test)]
mod tests {
    use super::{Value, clamp_immediate};

    #[test]
    fn wide_immediate_slice_bounds_do_not_wrap() {
        let wide = 1_i64 << 32;
        let positive = Value::int(wide).unwrap();
        let negative = Value::int(-wide).unwrap();
        assert_eq!(clamp_immediate(positive), wide.min(isize::MAX as i64) as isize);
        assert_eq!(clamp_immediate(negative), (-wide).max(isize::MIN as i64) as isize);
        assert_eq!(crate::list::unit_bounds(negative, positive, 3), (0, 3));
        assert_eq!(crate::list::unit_bounds(positive, Value::NONE, 3), (3, 0));
    }
}
