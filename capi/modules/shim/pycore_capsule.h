// x2 shim for CPython's internal pycore_capsule.h (ADR 0082).
#ifndef X2_SHIM_PYCORE_CAPSULE_H
#define X2_SHIM_PYCORE_CAPSULE_H

// Accepts a capsule's GC traverse/clear functions (Objects/capsule.c). x2 does not collect
// cycles through C objects (ADR 0051), so the functions are not kept.
static inline int
_PyCapsule_SetTraverse(PyObject *op, traverseproc traverse_func, inquiry clear_func)
{
    (void)traverse_func;
    (void)clear_func;
    if (op == NULL || !PyCapsule_CheckExact(op) || PyCapsule_GetPointer(op, PyCapsule_GetName(op)) == NULL) {
        PyErr_Clear();
        PyErr_SetString(PyExc_ValueError,
                        "_PyCapsule_SetTraverse called with invalid PyCapsule object");
        return -1;
    }
    return 0;
}

#endif
