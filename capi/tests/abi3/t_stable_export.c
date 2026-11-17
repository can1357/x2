/* A stable-ABI module built for CPython 3.15's limited API: a PEP 793 export hook whose slots
   declare the stable ABI in Py_mod_abi, so x2 checks it (ADR 0078); Py_SIZE and Py_TYPE are
   function calls at this limited API version. */

#define Py_LIMITED_API 0x030F0000
#include <Python.h>

static PyObject *
describe(PyObject *module, PyObject *arg)
{
    return Py_BuildValue("(sn)", PyType_GetFlags(Py_TYPE(arg)) & Py_TPFLAGS_LIST_SUBCLASS
                                     ? "list" : "other",
                         PyList_Check(arg) || PyTuple_Check(arg) ? Py_SIZE(arg) : -1);
}

static PyMethodDef export_methods[] = {
    {"describe", describe, METH_O, "describe(obj)"},
    {NULL, NULL, 0, NULL},
};

PyABIInfo_VAR(abi_info);

static PySlot export_slots[] = {
    PySlot_STATIC_DATA(Py_mod_abi, &abi_info),
    PySlot_STATIC_DATA(Py_mod_name, "t_stable_export"),
    PySlot_STATIC_DATA(Py_mod_doc, "A PEP 793 stable-ABI module."),
    PySlot_STATIC_DATA(Py_mod_methods, export_methods),
    PySlot_END,
};

PyMODEXPORT_FUNC PyModExport_t_stable_export(void);

PyMODEXPORT_FUNC
PyModExport_t_stable_export(void)
{
    return export_slots;
}
