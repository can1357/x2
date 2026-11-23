/* Instances of a static type created (PyObject_New) and stored in the module dict before the
   type's PyType_Ready, which PyInit runs last: f2py's PyFortran_Type in scipy's _fblas.
   CPython allows it; the objects are usable once the module is imported. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

typedef struct {
    PyObject_HEAD
    long value;
} LateObject;

static PyTypeObject Late_Type;

static void
late_dealloc(PyObject *self)
{
    PyObject_Free(self);
}

static PyObject *
late_repr(PyObject *self)
{
    return PyUnicode_FromFormat("<Late %ld>", ((LateObject *)self)->value);
}

static PyObject *
late_call(PyObject *self, PyObject *args, PyObject *kwds)
{
    long add = 0;
    if (!PyArg_ParseTuple(args, "|l", &add)) {
        return NULL;
    }
    return PyLong_FromLong(((LateObject *)self)->value + add);
}

static PyObject *
late_double(PyObject *self, PyObject *unused)
{
    return PyLong_FromLong(2 * ((LateObject *)self)->value);
}

static PyMethodDef late_methods[] = {
    {"double", late_double, METH_NOARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static PyTypeObject Late_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_lateready.Late",
    .tp_basicsize = sizeof(LateObject),
    .tp_dealloc = late_dealloc,
    .tp_repr = late_repr,
    .tp_call = late_call,
    .tp_flags = Py_TPFLAGS_DEFAULT,
    .tp_methods = late_methods,
};

static PyObject *
late_new(long value)
{
    LateObject *o = PyObject_New(LateObject, &Late_Type);
    if (o == NULL) {
        return NULL;
    }
    o->value = value;
    return (PyObject *)o;
}

static struct PyModuleDef moduledef = {
    PyModuleDef_HEAD_INIT, "t_lateready", NULL, -1, NULL,
};

PyMODINIT_FUNC
PyInit_t_lateready(void)
{
    PyObject *module = PyModule_Create(&moduledef);
    if (module == NULL) {
        return NULL;
    }
    PyObject *dict = PyModule_GetDict(module);
    /* f2py's order: the objects first, into the module dict... */
    for (long i = 1; i <= 3; i++) {
        char name[16];
        PyOS_snprintf(name, sizeof(name), "early%ld", i);
        PyObject *o = late_new(10 * i);
        if (o == NULL || PyDict_SetItemString(dict, name, o) < 0) {
            Py_XDECREF(o);
            Py_DECREF(module);
            return NULL;
        }
        Py_DECREF(o);
    }
    PyObject *listed = Py_BuildValue("[N]", late_new(7));
    if (listed == NULL || PyModule_Add(module, "listed", listed) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    /* ...then the type. */
    if (PyType_Ready(&Late_Type) < 0 || PyModule_AddType(module, &Late_Type) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    return module;
}
