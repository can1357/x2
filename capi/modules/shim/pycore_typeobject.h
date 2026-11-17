// x2 shim for CPython's internal pycore_typeobject.h (ADR 0082), with the
// pycore_moduleobject.h helper it pulls in.
#ifndef X2_SHIM_PYCORE_TYPEOBJECT_H
#define X2_SHIM_PYCORE_TYPEOBJECT_H

// The state of the module that defined the heap type `type`.
static inline void *
_PyType_GetModuleState(PyTypeObject *type)
{
    return PyType_GetModuleState(type);
}

// The state of module object `mod`.
static inline void *
_PyModule_GetState(PyObject *mod)
{
    return PyModule_GetState(mod);
}

#endif
