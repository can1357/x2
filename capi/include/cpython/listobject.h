#ifndef Py_CPYTHON_LISTOBJECT_H
#  error "this header file must not be included directly"
#endif

/* x2: the items live in the x2 list (mutable from Python code), so the
   fields are private and every accessor below is a call; Py_SIZE() of a list
   mirror reads the live length (_Py_X2_LIVE_SIZE_FLAG). */
typedef struct {
    PyObject_VAR_HEAD
    PyObject **_x2_item;
    Py_ssize_t _x2_allocated;
} PyListObject;

/* Borrowed item (no checks), new item (steals value, no checks) and the item
   array of PySequence_Fast_ITEMS() (borrowed, valid until the list changes). */
PyAPI_FUNC(PyObject *) _PyX2_ListGetItem(PyObject *op, Py_ssize_t index);
PyAPI_FUNC(void) _PyX2_ListSetItem(PyObject *op, Py_ssize_t index, PyObject *value);
PyAPI_FUNC(PyObject **) _PyX2_ListItems(PyObject *op);

/* Cast argument to PyListObject* type. */
#define _PyList_CAST(op) \
    (assert(PyList_Check(op)), _Py_CAST(PyListObject*, (op)))

// Macros and static inline functions, trading safety for speed

static inline Py_ssize_t PyList_GET_SIZE(PyObject *op) {
    PyListObject *list = _PyList_CAST(op);
#ifdef Py_GIL_DISABLED
    return _Py_atomic_load_ssize_relaxed(&(_PyVarObject_CAST(list)->ob_size));
#else
    return Py_SIZE(list);
#endif
}
#define PyList_GET_SIZE(op) PyList_GET_SIZE(_PyObject_CAST(op))

#define PyList_GET_ITEM(op, index) \
    _PyX2_ListGetItem(_PyObject_CAST(_PyList_CAST(op)), (index))

static inline void
PyList_SET_ITEM(PyObject *op, Py_ssize_t index, PyObject *value) {
    assert(PyList_Check(op));
    assert(0 <= index);
    _PyX2_ListSetItem(op, index, value);
}
#define PyList_SET_ITEM(op, index, value) \
    PyList_SET_ITEM(_PyObject_CAST(op), (index), _PyObject_CAST(value))

PyAPI_FUNC(int) PyList_Extend(PyObject *self, PyObject *iterable);
PyAPI_FUNC(int) PyList_Clear(PyObject *self);
