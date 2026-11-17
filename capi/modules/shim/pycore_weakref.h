// x2 shim for CPython's internal pycore_weakref.h (ADR 0082).
#ifndef X2_SHIM_PYCORE_WEAKREF_H
#define X2_SHIM_PYCORE_WEAKREF_H

// Clears the weak references to `obj` in a tp_dealloc, as CPython's default build does.
#define FT_CLEAR_WEAKREFS(obj, weakref_list)    \
    do {                                        \
        if ((weakref_list) != NULL) {           \
            PyObject_ClearWeakRefs(obj);        \
        }                                       \
    } while (0)

#endif
