// x2 shim for CPython's internal pycore_namespace.h (ADR 0082): _PyNamespace_New() through
// types.SimpleNamespace.
#ifndef X2_SHIM_PYCORE_NAMESPACE_H
#define X2_SHIM_PYCORE_NAMESPACE_H

// A new types.SimpleNamespace holding the items of the dict KWDS (or none when NULL), as
// Objects/namespaceobject.c builds it.
static inline PyObject *
_PyNamespace_New(PyObject *kwds)
{
    PyObject *type = PyImport_ImportModuleAttrString("types", "SimpleNamespace");
    if (type == NULL) {
        return NULL;
    }
    PyObject *namespace = PyObject_VectorcallDict(type, NULL, 0, kwds);
    Py_DECREF(type);
    return namespace;
}

#endif
