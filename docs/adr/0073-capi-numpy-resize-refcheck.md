# 0073 — C API: `ndarray.resize(refcheck=True)` refuses arrays visible to Python

## Context

numpy 2.5.5 `PyArray_Resize_int` (`numpy/_core/src/multiarray/shape.c:90-113`), for Python
≥ 3.14: unless `PyUnstable_Object_IsUniquelyReferenced(self)` is true it raises `ValueError`
("cannot resize an array that may be referenced by another object … possible false positive"
when `Py_REFCNT(self) == 2`, else "cannot resize an array that references or is referenced").
CPython 3.14+ passes `self` borrowed and loads locals borrowed, so `def f(): x = np.eye(3);
x.resize(5)` sees a count of 1 and resizes.

Under ADR 0050 an object that crossed into Python (a bound C object) has a C-only count: the
references held by x2 frames, containers and closures are not counted. Answering "unique" from
the C count alone would be memory-safe for numpy (every holder of the array's *data* — views
through `base`, buffer exports, memoryviews — holds a C reference), but
`PyUnstable_Object_IsUniquelyReferenced` is also what C code (Cython, pythoncapi-compat, CPython
modules) uses to mutate immutable objects in place (`_PyTuple_Resize`-style reuse, in-place
string concatenation); a "unique" answer for an object Python still references would let C
change a tuple or str that Python code holds. An exact answer needs a census of every x2
reference to the object at the call (an O(heap) walk of traced fields, the precise roots, and
knowledge of which value-stack slot is the borrowed receiver copy of a local), which the tracing
heap does not keep and the conservative native-stack scan cannot make exact.

## Decision

- The three uniqueness queries stay conservative and mutually consistent:
  `PyUnstable_Object_IsUniquelyReferenced(op)` ⇔ `Py_REFCNT(op) == 1` and `op` has no x2
  identity (never bound); `PyUnstable_Object_IsUniqueReferencedTemporary(op)` is 0 (it implies
  uniquely referenced, and no C call knows its stack temporaries here); `Py_REFCNT` (inline and
  exported) is the C count. Every "unique" answer is therefore true; for objects visible to
  Python the answer is always "not unique".
- Consequently `ndarray.resize()` with the default `refcheck=True` raises `ValueError` for any
  array that Python code can see (one of numpy's two messages, depending on the C count at that
  moment); `refcheck=False` resizes, as numpy documents for PyPy, which has the same deviation.
- numpy's tests that resize an array held only by a local are deselected with reason
  `refcount` (`capi/tests/numpy/deselect.txt`); the tests that expect the refusal
  (`test_check_reference`, `test_check_reference_2`, `test_check_weakref`) keep passing.

## Evidence

On the frozen build `target/x2-next` (11:48) with numpy 2.5.5 (`-k 'Resize or SizeOf or
blasdot or resize'`, ctypes stubbed): 13 refcheck failures — `TestResize::{test_basic,
test_check_reference_module_scope, test_int_shape, test_freeform_shape, test_zeros_appended,
test_obj_obj, test_obj_obj_shrinking[O], test_obj_obj_shrinking[O,O]}`,
`TestSizeOf::{test_resize, test_resize_structured[u4,f4], test_resize_structured[u4,O]}`,
`test_regression::TestRegression::test_blasdot_uninitialized_memory`,
`test_stringdtype::test_resize_method`; 17 related tests pass. numpy's own test suite skips or
passes `refcheck=False` for these under PyPy (`IS_PYPY`).
