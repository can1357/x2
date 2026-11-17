// x2 shim for CPython's internal pycore_dict.h (ADR 0082), with the pycore_object.h helpers
// it pulls in.
#ifndef X2_SHIM_PYCORE_DICT_H
#define X2_SHIM_PYCORE_DICT_H

#include "pycore_object.h"

// A new dict with the items of the dict or frozendict `o`.
static inline PyObject *
_PyDict_CopyAsDict(PyObject *o)
{
    PyObject *copy = PyDict_New();
    if (copy != NULL && PyDict_Update(copy, o) < 0) {
        Py_CLEAR(copy);
    }
    return copy;
}

#endif
