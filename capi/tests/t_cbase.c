/* __base__ of a static type whose tp_base (an abstract C class, like numpy's floating) is not
   the solid base that lays out its instances (float): CPython reports tp_base. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static PyTypeObject Abstract_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_cbase.Abstract",
    .tp_basicsize = sizeof(PyObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
};

static PyTypeObject Concrete_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_cbase.Concrete",
    .tp_basicsize = sizeof(PyFloatObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_cbase", NULL, -1, NULL,
};

PyMODINIT_FUNC
PyInit_t_cbase(void)
{
    if (PyType_Ready(&Abstract_Type) < 0) {
        return NULL;
    }
    Concrete_Type.tp_base = &Abstract_Type;
    Concrete_Type.tp_bases = PyTuple_Pack(2, (PyObject *)&Abstract_Type, (PyObject *)&PyFloat_Type);
    if (Concrete_Type.tp_bases == NULL || PyType_Ready(&Concrete_Type) < 0) {
        return NULL;
    }
    PyObject *m = PyModule_Create(&module_def);
    if (m == NULL) {
        return NULL;
    }
    if (PyModule_AddObjectRef(m, "Abstract", (PyObject *)&Abstract_Type) < 0
        || PyModule_AddObjectRef(m, "Concrete", (PyObject *)&Concrete_Type) < 0) {
        Py_DECREF(m);
        return NULL;
    }
    return m;
}
