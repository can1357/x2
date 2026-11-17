// x2 shim for CPython's internal pycore_tuple.h (ADR 0082).
#ifndef X2_SHIM_PYCORE_TUPLE_H
#define X2_SHIM_PYCORE_TUPLE_H

// A new tuple (first, second); new references to both items.
static inline PyObject *
_PyTuple_FromPair(PyObject *first, PyObject *second)
{
    return PyTuple_Pack(2, first, second);
}

// A new tuple (first, second) that steals both references, even on failure.
static inline PyObject *
_PyTuple_FromPairSteal(PyObject *first, PyObject *second)
{
    PyObject *pair = PyTuple_Pack(2, first, second);
    Py_DECREF(first);
    Py_DECREF(second);
    return pair;
}

#endif
