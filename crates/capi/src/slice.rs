//! `sliceobject.h`: the `PySliceObject` mirror kind and the `PySlice_*` functions.
//!
//! A slice mirror holds owned references to the C objects of the slice's `start`, `stop` and
//! `step` (x2 slices are immutable, so the fields never go stale). Slices are only created
//! through x2 (`PySlice_New` builds an x2 slice), so the kind has no `bind`.

use core::ffi::c_int;
use core::ptr::null_mut;

use abi::Value;
use objects::slice::{self, Slice};
use objects::{Exc, Gc, PyResult, Rt, Slot, TypeFlags, int, number};

use crate::ffi::{Py_ssize_t, PyObject};
use crate::long::is_int;
use crate::mirror::{self, KindOps, MirrorKind};
use crate::object::bad_internal_call;
use crate::{refcnt, statics};

/// `PySliceObject` (CPython 3.15 `Include/cpython/sliceobject.h`).
#[repr(C)]
pub struct PySliceObject {
    /// Object header.
    pub ob_base: PyObject,
    /// `start` (owned; `Py_None` when omitted).
    pub start: *mut PyObject,
    /// `stop` (owned).
    pub stop: *mut PyObject,
    /// `step` (owned).
    pub step: *mut PyObject,
}

/// Size of a slice mirror.
const fn slice_size(_rt: &Rt, _value: Value) -> usize {
    size_of::<PySliceObject>()
}

/// Fills `start`, `stop` and `step` with new references to the parts' C objects.
///
/// # Safety
/// `op` is a fresh slice mirror of `value` (`KindOps` contract).
unsafe fn slice_init(rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    let Some(slice) = Gc::<Slice>::downcast(value) else {
        return Err(bad_internal_call(rt));
    };
    let (start, stop, step) = slice::parts(slice);
    let fields = op.cast::<PySliceObject>();
    // SAFETY: `op` is a fresh mirror of at least `PySliceObject` size.
    let targets = unsafe {
        [
            &raw mut (*fields).start,
            &raw mut (*fields).stop,
            &raw mut (*fields).step,
        ]
    };
    for (part, field) in [start, stop, step].into_iter().zip(targets) {
        // SAFETY: after init; the parts are live values held by the slice.
        let object = unsafe { mirror::try_new_ref(rt, part) }?;
        // SAFETY: `field` points into the fresh mirror.
        unsafe { field.write(object) };
    }
    Ok(())
}

/// Releases the three part references (null fields are skipped).
///
/// # Safety
/// `op` is a slice mirror being released (`KindOps` contract).
unsafe fn slice_clear(_rt: &mut Rt, op: *mut PyObject) {
    let fields = op.cast::<PySliceObject>();
    // SAFETY: the fields hold null or owned references.
    unsafe {
        for field in [
            &raw mut (*fields).start,
            &raw mut (*fields).stop,
            &raw mut (*fields).step,
        ] {
            let object = field.read();
            field.write(null_mut());
            refcnt::xdecref(object);
        }
    }
}

/// The operations of [`MirrorKind::Slice`].
static SLICE_OPS: KindOps = KindOps {
    size: slice_size,
    init: slice_init,
    bind: None,
    refresh: None,
    clear: Some(slice_clear),
    live_size: None,
    set_live_size: None,
};

/// Registers the slice mirror kind (`docs/contracts/capi.md` §3.2).
pub fn init() {
    // SAFETY: called by `crate::init` on the interpreter thread, after the state exists.
    unsafe { mirror::register_kind(MirrorKind::Slice, &SLICE_OPS) };
}

/// `slice(start, stop)` of two machine indices (`_PySlice_FromIndices`).
pub fn from_indices(rt: &mut Rt, start: Py_ssize_t, stop: Py_ssize_t) -> PyResult<Value> {
    let start = int::from_i64(rt, start as i64)?;
    let stop = int::from_i64(rt, stop as i64)?;
    slice::new(rt, start, stop, Value::NONE)
}

/// The x2 slice of `op`, `SystemError` for anything else.
///
/// # Safety
/// After [`crate::init`]; `op` is null or a valid object.
unsafe fn slice_of(rt: &mut Rt, op: *mut PyObject) -> PyResult<Gc<Slice>> {
    // SAFETY: forwarded caller contract.
    let value = unsafe { mirror::value(rt, op) }?;
    Gc::<Slice>::downcast(value).ok_or_else(|| bad_internal_call(rt))
}

/// `PySlice_New`: `slice(start, stop, step)`; null parts are `None`.
///
/// # Safety
/// Exported-function contract; arguments null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySlice_New(
    start: *mut PyObject,
    stop: *mut PyObject,
    step: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: arguments null or valid (caller contract).
    let result = unsafe { new_slice(rt, start, stop, step) };
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// The x2 value of a slice part; `None` for null.
///
/// # Safety
/// After [`crate::init`]; `op` is null or a valid object.
unsafe fn part_value(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    if op.is_null() {
        return Ok(Value::NONE);
    }
    // SAFETY: caller contract.
    unsafe { mirror::value(rt, op) }
}

/// `slice(start, stop, step)` of C objects (null parts are `None`).
///
/// # Safety
/// After [`crate::init`]; arguments null or valid objects.
unsafe fn new_slice(
    rt: &mut Rt,
    start: *mut PyObject,
    stop: *mut PyObject,
    step: *mut PyObject,
) -> PyResult<Value> {
    // SAFETY: caller contract.
    let (start, stop, step) = unsafe {
        (
            part_value(rt, start)?,
            part_value(rt, stop)?,
            part_value(rt, step)?,
        )
    };
    slice::new(rt, start, stop, step)
}

/// `_PySlice_FromIndices`: `slice(start, stop)` (new reference).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PySlice_FromIndices(
    start: Py_ssize_t,
    stop: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = from_indices(rt, start, stop);
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// The `TypeError` of [`_PyEval_SliceIndex`] and [`_PyEval_SliceIndexNotNone`] for an object
/// without `__index__` (CPython 3.15.2 uses this text for both).
const SLICE_INDEX_MESSAGE: &str = "slice indices must be integers or have an __index__ method";

/// CPython's `_PyEval_SliceIndexNotNone` body: `v.__index__()` clamped to `Py_ssize_t` into
/// `*pi`; 1, or 0 with `TypeError` (no `__index__`) or the `__index__` error.
///
/// # Safety
/// After init, on the interpreter thread; `v` a valid object, `pi` writable.
unsafe fn slice_index(v: *mut PyObject, pi: *mut Py_ssize_t) -> c_int {
    // SAFETY: caller contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let Ok(value) = (unsafe { mirror::value(rt, v) }) else {
        return 0;
    };
    if !is_int(rt, value) && rt.type_of(value).slot(Slot::Index).is_none() {
        let _ = rt.raise(Exc::TypeError, SLICE_INDEX_MESSAGE);
        return 0;
    }
    let Ok(exact) = number::index(rt, value) else {
        return 0;
    };
    let clamped = int::to_i64(exact).map_or_else(
        || {
            if int::is_negative(exact) {
                Py_ssize_t::MIN
            } else {
                Py_ssize_t::MAX
            }
        },
        |n| n as Py_ssize_t,
    );
    // SAFETY: writable (caller contract).
    unsafe { *pi = clamped };
    1
}

/// `_PyEval_SliceIndex` (`cpython/ceval.h`): a slice bound as a clamped `Py_ssize_t` in `*pi`
/// (`None` leaves `*pi` unchanged); 1, or 0 with an exception.
///
/// # Safety
/// Exported-function contract; `v` a valid object, `pi` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyEval_SliceIndex(v: *mut PyObject, pi: *mut Py_ssize_t) -> c_int {
    if v == statics::none() {
        return 1;
    }
    // SAFETY: forwarded caller contract.
    unsafe { slice_index(v, pi) }
}

/// `_PyEval_SliceIndexNotNone` (`cpython/ceval.h`): as [`_PyEval_SliceIndex`], with `None`
/// refused (`TypeError`).
///
/// # Safety
/// Exported-function contract; `v` a valid object, `pi` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyEval_SliceIndexNotNone(v: *mut PyObject, pi: *mut Py_ssize_t) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { slice_index(v, pi) }
}

/// `PySlice_Unpack`: the slice's parts as clamped machine indices (`__index__` of each; `None`
/// gives the defaults for the step's sign); `ValueError` for a zero step. 0 or -1.
///
/// # Safety
/// Exported-function contract; `slice` a slice, the out pointers valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySlice_Unpack(
    slice: *mut PyObject,
    start: *mut Py_ssize_t,
    stop: *mut Py_ssize_t,
    step: *mut Py_ssize_t,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let result = unsafe { slice_of(rt, slice) }.and_then(|slice| slice::unpack(rt, slice));
    match result {
        Ok((a, b, c)) => {
            // SAFETY: valid out pointers (caller contract).
            unsafe {
                *start = a;
                *stop = b;
                *step = c;
            }
            0
        }
        Err(_) => -1,
    }
}

/// `PySlice_AdjustIndices`: clamps unpacked bounds to a sequence of `length` items and returns
/// the number of selected items.
///
/// # Safety
/// `start` and `stop` are valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySlice_AdjustIndices(
    length: Py_ssize_t,
    start: *mut Py_ssize_t,
    stop: *mut Py_ssize_t,
    step: Py_ssize_t,
) -> Py_ssize_t {
    // SAFETY: valid pointers (caller contract).
    let (first, last) = unsafe { (*start, *stop) };
    let (first, last, count) = adjust(length, first, last, step);
    // SAFETY: as above.
    unsafe {
        *start = first;
        *stop = last;
    }
    count
}

/// CPython's `PySlice_AdjustIndices` arithmetic (wrapping where CPython's C would overflow on
/// invalid input; a zero step selects nothing).
fn adjust(length: isize, start: isize, stop: isize, step: isize) -> (isize, isize, isize) {
    let clamp = |index: isize| {
        if index < 0 {
            let index = index.wrapping_add(length);
            if index < 0 {
                if step < 0 { -1 } else { 0 }
            } else {
                index
            }
        } else if index >= length {
            if step < 0 {
                length.wrapping_sub(1)
            } else {
                length
            }
        } else {
            index
        }
    };
    let start = clamp(start);
    let stop = clamp(stop);
    let count = if step < 0 {
        if stop < start {
            ((start.abs_diff(stop) - 1) / step.unsigned_abs() + 1) as isize
        } else {
            0
        }
    } else if step > 0 && start < stop {
        ((stop.abs_diff(start) - 1) / step.unsigned_abs() + 1) as isize
    } else {
        0
    };
    (start, stop, count)
}

/// `PySlice_GetIndicesEx`: [`PySlice_Unpack`] then [`PySlice_AdjustIndices`]; 0 or -1 (the
/// length is 0 on error).
///
/// # Safety
/// Exported-function contract; `slice` a slice, the out pointers valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySlice_GetIndicesEx(
    slice: *mut PyObject,
    length: Py_ssize_t,
    start: *mut Py_ssize_t,
    stop: *mut Py_ssize_t,
    step: *mut Py_ssize_t,
    slicelength: *mut Py_ssize_t,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe {
        if PySlice_Unpack(slice, start, stop, step) < 0 {
            *slicelength = 0;
            return -1;
        }
        *slicelength = PySlice_AdjustIndices(length, start, stop, *step);
    }
    0
}

/// One slice part as `PySlice_GetIndices` reads it.
enum LegacyPart {
    /// `None`: the default for the step's sign.
    Default,
    /// An int that fits `Py_ssize_t`.
    Index(isize),
    /// Anything else: a failure without an exception, as in CPython.
    Invalid,
}

/// Classifies one part for `PySlice_GetIndices`; an int out of range raises `OverflowError`.
fn legacy_part(rt: &mut Rt, value: Value) -> PyResult<LegacyPart> {
    if value.is_none() {
        return Ok(LegacyPart::Default);
    }
    let is_int = value.is_int_or_bool()
        || value.is_bigint()
        || rt.has_type_flags(value, TypeFlags::INT_SUBCLASS);
    if !is_int {
        return Ok(LegacyPart::Invalid);
    }
    let exact = int::to_exact(rt, value)?;
    match int::to_i64(exact).and_then(|n| isize::try_from(n).ok()) {
        Some(n) => Ok(LegacyPart::Index(n)),
        None => Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        )),
    }
}

/// `PySlice_GetIndices` (legacy): ints or `None` only; returns -1 *without* an exception for
/// a non-int part, a stop beyond `length`, a start at or beyond `length` or a zero step.
///
/// # Safety
/// Exported-function contract; `slice` a slice, the out pointers valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySlice_GetIndices(
    slice: *mut PyObject,
    length: Py_ssize_t,
    start: *mut Py_ssize_t,
    stop: *mut Py_ssize_t,
    step: *mut Py_ssize_t,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let Ok(slice) = (unsafe { slice_of(rt, slice) }) else {
        return -1;
    };
    let (start_value, stop_value, step_value) = slice::parts(slice);
    let step_n = match legacy_part(rt, step_value) {
        Ok(LegacyPart::Default) => 1,
        Ok(LegacyPart::Index(n)) => n,
        Ok(LegacyPart::Invalid) | Err(_) => return -1,
    };
    // SAFETY: valid out pointer (caller contract).
    unsafe { *step = step_n };
    let start_n = match legacy_part(rt, start_value) {
        Ok(LegacyPart::Default) if step_n < 0 => length.wrapping_sub(1),
        Ok(LegacyPart::Default) => 0,
        Ok(LegacyPart::Index(n)) if n < 0 => n.wrapping_add(length),
        Ok(LegacyPart::Index(n)) => n,
        Ok(LegacyPart::Invalid) | Err(_) => return -1,
    };
    // SAFETY: as above.
    unsafe { *start = start_n };
    let stop_n = match legacy_part(rt, stop_value) {
        Ok(LegacyPart::Default) if step_n < 0 => -1,
        Ok(LegacyPart::Default) => length,
        Ok(LegacyPart::Index(n)) if n < 0 => n.wrapping_add(length),
        Ok(LegacyPart::Index(n)) => n,
        Ok(LegacyPart::Invalid) | Err(_) => return -1,
    };
    // SAFETY: as above.
    unsafe { *stop = stop_n };
    if stop_n > length || start_n >= length || step_n == 0 {
        return -1;
    }
    0
}

/// `_PySlice_GetLongIndices`: `slice.indices(length)` as new references to arbitrary-size
/// ints; 0 or -1.
///
/// # Safety
/// Exported-function contract; `self_` a slice, `length` valid, the out pointers valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PySlice_GetLongIndices(
    self_: *mut PySliceObject,
    length: *mut PyObject,
    start_ptr: *mut *mut PyObject,
    stop_ptr: *mut *mut PyObject,
    step_ptr: *mut *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (caller contract).
    let result = unsafe { slice_of(rt, self_.cast()) }.and_then(|slice| {
        // SAFETY: as above.
        let length = unsafe { mirror::value(rt, length) }?;
        slice::indices_values(rt, slice, length)
    });
    let Ok((start, stop, step)) = result else {
        return -1;
    };
    let mut objects = [null_mut(); 3];
    for (index, value) in [start, stop, step].into_iter().enumerate() {
        // SAFETY: exported-function contract.
        let Ok(op) = (unsafe { mirror::try_new_ref(rt, value) }) else {
            for op in objects {
                // SAFETY: null or our new references.
                unsafe { refcnt::xdecref(op) };
            }
            return -1;
        };
        if let Some(slot) = objects.get_mut(index) {
            *slot = op;
        }
    }
    // SAFETY: valid out pointers (caller contract).
    unsafe {
        *start_ptr = objects[0];
        *stop_ptr = objects[1];
        *step_ptr = objects[2];
    }
    0
}

#[cfg(test)]
mod tests {
    use super::adjust;

    #[test]
    fn adjust_matches_cpython() {
        // Expected values from the oracle (PySlice_AdjustIndices through capi/tests/w9_api.c).
        assert_eq!(adjust(10, -3, 100, 1), (7, 10, 3));
        assert_eq!(adjust(10, 100, -100, -2), (9, -1, 5));
        assert_eq!(adjust(10, 5, 2, 1), (5, 2, 0));
        assert_eq!(adjust(5, 0, isize::MAX, 1), (0, 5, 5));
        assert_eq!(adjust(5, isize::MAX, isize::MIN, -1), (4, -1, 5));
        assert_eq!(adjust(5, 1, 8, 0), (1, 5, 0));
    }
}
