/* A free-threading-agnostic stable-ABI module (PEP 803, abi3t) built for CPython 3.15: the
   PyObject is opaque, so reference counts, types and sizes are function calls; x2 loads it
   from a .abi3t.so file like CPython's default build (ADR 0123). */

#define Py_TARGET_ABI3T 0x030F0000
#include <Python.h>

static PyObject *
add(PyObject *module, PyObject *args)
{
    PyObject *a, *b;
    if (!PyArg_ParseTuple(args, "OO", &a, &b)) {
        return NULL;
    }
    return PyNumber_Add(a, b);
}

static PyObject *
describe(PyObject *module, PyObject *arg)
{
    Py_ssize_t length = PyObject_Length(arg);
    if (length < 0) {
        return NULL;
    }
    PyObject *type = (PyObject *)Py_TYPE(arg);
    Py_INCREF(type);
    PyObject *result = Py_BuildValue("(Oni)", type, length, Py_IsNone(arg));
    Py_DECREF(type);
    return result;
}

static PyObject *
guarded_repr(PyObject *module, PyObject *arg)
{
    PyObject *result;
    Py_BEGIN_CRITICAL_SECTION(arg);
    result = PyObject_Repr(arg);
    Py_END_CRITICAL_SECTION();
    return result;
}

static PyMethodDef abi3t_methods[] = {
    {"add", add, METH_VARARGS, "add(a, b)"},
    {"describe", describe, METH_O, "describe(obj)"},
    {"guarded_repr", guarded_repr, METH_O, "guarded_repr(obj)"},
    {NULL, NULL, 0, NULL},
};

PyABIInfo_VAR(abi_info);

static PySlot abi3t_slots[] = {
    PySlot_STATIC_DATA(Py_mod_abi, &abi_info),
    PySlot_STATIC_DATA(Py_mod_name, "t_stable_abi3t"),
    PySlot_STATIC_DATA(Py_mod_doc, "An abi3t module."),
    PySlot_STATIC_DATA(Py_mod_methods, abi3t_methods),
    PySlot_STATIC_DATA(Py_mod_gil, Py_MOD_GIL_NOT_USED),
    PySlot_END,
};

PyMODEXPORT_FUNC
PyModExport_t_stable_abi3t(void)
{
    return abi3t_slots;
}
