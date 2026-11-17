/* numpy's `str_`: a static type with tp_base str, bases (str, X) where X has nb_add/nb_multiply,
   and no tp_as_number of its own. CPython leaves its nb_add/nb_multiply NULL (str's suite is
   shared after inheritance), so `S + X()` reaches X's reflected slot instead of str's
   `__add__`; a Python subclass gets slot_nb_add, which calls str's `__add__`. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static PyObject *
x_binary(const char *name, PyObject *a, PyObject *b)
{
    if (PyLong_Check(a) || PyLong_Check(b)) {
        Py_RETURN_NOTIMPLEMENTED;
    }
    return Py_BuildValue("(sss)", name, Py_TYPE(a)->tp_name, Py_TYPE(b)->tp_name);
}

static PyObject *
x_add(PyObject *a, PyObject *b)
{
    return x_binary("X.add", a, b);
}

static PyObject *
x_multiply(PyObject *a, PyObject *b)
{
    return x_binary("X.mul", a, b);
}

static PyNumberMethods x_as_number = {
    .nb_add = x_add,
    .nb_multiply = x_multiply,
};

static PyTypeObject X_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_strnum.X",
    .tp_basicsize = sizeof(PyObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_as_number = &x_as_number,
    .tp_new = PyType_GenericNew,
};

static PyTypeObject S_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_strnum.S",
    .tp_basicsize = sizeof(PyUnicodeObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE | Py_TPFLAGS_UNICODE_SUBCLASS,
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "t_strnum", NULL, 0, NULL, NULL, NULL, NULL, NULL,
};

PyMODINIT_FUNC
PyInit_t_strnum(void)
{
    if (PyType_Ready(&X_Type) < 0) {
        return NULL;
    }
    S_Type.tp_base = &PyUnicode_Type;
    S_Type.tp_bases = PyTuple_Pack(2, (PyObject *)&PyUnicode_Type, (PyObject *)&X_Type);
    if (S_Type.tp_bases == NULL || PyType_Ready(&S_Type) < 0) {
        return NULL;
    }
    PyObject *m = PyModule_Create(&module);
    if (m != NULL && (PyModule_AddObjectRef(m, "X", (PyObject *)&X_Type) < 0
                      || PyModule_AddObjectRef(m, "S", (PyObject *)&S_Type) < 0)) {
        Py_CLEAR(m);
    }
    return m;
}
