#ifndef Py_CPYTHON_BYTEARRAYOBJECT_H
#  error "this header file must not be included directly"
#endif

/* Object layout */
/* x2: the buffer lives in the x2 bytearray; fields private, accessors call
   the runtime; Py_SIZE() reads the live length (_Py_X2_LIVE_SIZE_FLAG). */
typedef struct {
    PyObject_VAR_HEAD
    Py_ssize_t _x2_alloc;
    char *_x2_bytes;
    char *_x2_start;
    Py_ssize_t _x2_exports;
    PyObject *_x2_bytes_object;
} PyByteArrayObject;

PyAPI_FUNC(char *) _PyX2_ByteArrayData(PyObject *op);

/* Macros and static inline functions, trading safety for speed */
#define _PyByteArray_CAST(op) \
    (assert(PyByteArray_Check(op)), _Py_CAST(PyByteArrayObject*, op))

static inline char* PyByteArray_AS_STRING(PyObject *op)
{
    assert(PyByteArray_Check(op));
    return _PyX2_ByteArrayData(op);
}
#define PyByteArray_AS_STRING(self) PyByteArray_AS_STRING(_PyObject_CAST(self))

static inline Py_ssize_t PyByteArray_GET_SIZE(PyObject *op) {
    PyByteArrayObject *self = _PyByteArray_CAST(op);
#ifdef Py_GIL_DISABLED
    return _Py_atomic_load_ssize_relaxed(&(_PyVarObject_CAST(self)->ob_size));
#else
    return Py_SIZE(self);
#endif
}
#define PyByteArray_GET_SIZE(self) PyByteArray_GET_SIZE(_PyObject_CAST(self))
