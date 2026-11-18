// x2 shim for CPython's internal pycore_long.h (ADR 0082): the argument-clinic converters
// for unsigned C integers, as Objects/longobject.c defines them, _PyLong_GetZero() and
// _PyLong_GetOne().
#ifndef X2_SHIM_PYCORE_LONG_H
#define X2_SHIM_PYCORE_LONG_H

// CPython reaches pycore_pymem.h and <stdbool.h> through this header (pycore_runtime.h).
#include <stdbool.h>
#include "pycore_pymem.h"

// A borrowed reference to the int 0 (CPython's immortal small int; here one reference per
// translation unit, kept for the life of the process).
static inline PyObject *
_PyLong_GetZero(void)
{
    static PyObject *zero;
    if (zero == NULL) {
        zero = PyLong_FromLong(0);
    }
    return zero;
}

// A borrowed reference to the int 1, kept like _PyLong_GetZero()'s.
static inline PyObject *
_PyLong_GetOne(void)
{
    static PyObject *one;
    if (one == NULL) {
        one = PyLong_FromLong(1);
    }
    return one;
}

// Whether the int OP is negative (CPython reads the sign bits of the object; here its sign).
static inline int
_PyLong_IsNegative(const PyLongObject *op)
{
    int sign;
    (void)PyLong_GetSign((PyObject *)op, &sign);
    return sign < 0;
}

// Whether the int OP is zero.
static inline int
_PyLong_IsZero(const PyLongObject *op)
{
    int sign;
    (void)PyLong_GetSign((PyObject *)op, &sign);
    return sign == 0;
}

// The int OBJ in BASE 2, 8, 10 or 16 with CPython's prefixes (`-0x1f`), as bin(), oct(),
// int.__repr__() and hex() write it.
static inline PyObject *
_PyLong_Format(PyObject *obj, int base)
{
    return PyNumber_ToBase(obj, base);
}

#define _X2_UNSIGNED_INT_CONVERTER(NAME, TYPE)                     \
static inline int                                                   \
_PyLong_##NAME##_Converter(PyObject *obj, void *ptr)                \
{                                                                   \
    Py_ssize_t bytes = PyLong_AsNativeBytes(obj, ptr, sizeof(TYPE), \
            Py_ASNATIVEBYTES_NATIVE_ENDIAN |                        \
            Py_ASNATIVEBYTES_ALLOW_INDEX |                          \
            Py_ASNATIVEBYTES_REJECT_NEGATIVE |                      \
            Py_ASNATIVEBYTES_UNSIGNED_BUFFER);                      \
    if (bytes < 0) {                                                \
        return 0;                                                   \
    }                                                               \
    if ((size_t)bytes > sizeof(TYPE)) {                             \
        PyErr_SetString(PyExc_OverflowError,                        \
                        "Python int too large for C "#TYPE);        \
        return 0;                                                   \
    }                                                               \
    return 1;                                                       \
}

_X2_UNSIGNED_INT_CONVERTER(UnsignedInt, unsigned int)
_X2_UNSIGNED_INT_CONVERTER(UnsignedLong, unsigned long)
_X2_UNSIGNED_INT_CONVERTER(UnsignedLongLong, unsigned long long)
_X2_UNSIGNED_INT_CONVERTER(Size_t, size_t)

#undef _X2_UNSIGNED_INT_CONVERTER

#endif
