// x2 shim for CPython's internal pycore_object.h (ADR 0082).
#ifndef X2_SHIM_PYCORE_OBJECT_H
#define X2_SHIM_PYCORE_OBJECT_H

// tp_traverse helper of a heap type's instances: visit the type.
static inline int
_PyObject_VisitType(PyObject *op, visitproc visit, void *arg)
{
    Py_VISIT(Py_TYPE(op));
    return 0;
}

// The fixed size of instances of `typeobj`.
#define _PyObject_SIZE(typeobj) ((typeobj)->tp_basicsize)

// Whether `ob` has exactly one reference (x2's mirror count; never for a bound object).
#define _PyObject_IsUniquelyReferenced(ob) PyUnstable_Object_IsUniquelyReferenced(ob)

#endif
