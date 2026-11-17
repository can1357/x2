/* A heap type with an instance dict at tp_dictoffset (numpy's _ArrayFunctionDispatcher pattern):
   attributes set before and after the first __dict__ access must all persist. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stddef.h>

typedef struct {
    PyObject_HEAD
    PyObject *dict;
} Thing;

static int
thing_traverse(PyObject *self, visitproc visit, void *arg)
{
    Py_VISIT(((Thing *)self)->dict);
    Py_VISIT(Py_TYPE(self));
    return 0;
}

static int
thing_clear(PyObject *self)
{
    Py_CLEAR(((Thing *)self)->dict);
    return 0;
}

static void
thing_dealloc(PyObject *self)
{
    PyTypeObject *tp = Py_TYPE(self);
    PyObject_GC_UnTrack(self);
    thing_clear(self);
    tp->tp_free(self);
    Py_DECREF(tp);
}

static PyObject *
thing_peek(PyObject *self, PyObject *key)
{
    PyObject *dict = ((Thing *)self)->dict;
    if (dict == NULL) {
        return PyUnicode_FromString("<no dict>");
    }
    PyObject *value = PyDict_GetItemWithError(dict, key);
    if (value == NULL) {
        return PyErr_Occurred() ? NULL : PyUnicode_FromString("<missing>");
    }
    return Py_NewRef(value);
}

static PyMemberDef thing_members[] = {
    {"__dictoffset__", Py_T_PYSSIZET, offsetof(Thing, dict), Py_READONLY, NULL},
    {NULL},
};

static PyMethodDef thing_methods[] = {
    {"peek", thing_peek, METH_O, "the C-side dict entry"},
    {NULL},
};

static PyGetSetDef thing_getset[] = {
    {"__dict__", PyObject_GenericGetDict, PyObject_GenericSetDict, NULL, NULL},
    {NULL},
};

static PyType_Slot thing_slots[] = {
    {Py_tp_traverse, thing_traverse},
    {Py_tp_clear, thing_clear},
    {Py_tp_dealloc, thing_dealloc},
    {Py_tp_members, thing_members},
    {Py_tp_methods, thing_methods},
    {Py_tp_getset, thing_getset},
    {0, NULL},
};

static PyType_Spec thing_spec = {
    "t_dictoffset.Thing", sizeof(Thing), 0,
    Py_TPFLAGS_DEFAULT | Py_TPFLAGS_HAVE_GC | Py_TPFLAGS_BASETYPE, thing_slots,
};

static int
exec_module(PyObject *module)
{
    PyObject *type = PyType_FromModuleAndSpec(module, &thing_spec, NULL);
    if (type == NULL) {
        return -1;
    }
    ((PyTypeObject *)type)->tp_dictoffset = offsetof(Thing, dict);
    return PyModule_Add(module, "Thing", type);
}

static PyModuleDef_Slot module_slots[] = {
    {Py_mod_exec, exec_module},
    {0, NULL},
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "t_dictoffset", NULL, 0, NULL, module_slots, NULL, NULL, NULL,
};

PyMODINIT_FUNC
PyInit_t_dictoffset(void)
{
    return PyModuleDef_Init(&module);
}
