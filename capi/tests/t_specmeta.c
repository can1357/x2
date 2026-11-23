/* Heap types from specs over bases with metaclasses: the metaclass is derived from the bases,
   and one with its own tp_new (abc.ABCMeta, a Python __new__) is refused when requested.
   run_t_specmeta.py checks what CPython and x2 share; run_t_specmeta_x2.py checks x2's
   handling of an unrequested one (Cython's `cdef class KeyValueMetadata(_Metadata, Mapping)`
   in pyarrow, ADR 0178), which CPython refuses. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

typedef struct {
    PyObject_HEAD
    PyObject *data;
} MetaObject;

static int
meta_traverse(PyObject *self, visitproc visit, void *arg)
{
    Py_VISIT(Py_TYPE(self));
    Py_VISIT(((MetaObject *)self)->data);
    return 0;
}

static int
meta_clear(PyObject *self)
{
    Py_CLEAR(((MetaObject *)self)->data);
    return 0;
}

static void
meta_dealloc(PyObject *self)
{
    PyTypeObject *tp = Py_TYPE(self);
    PyObject_GC_UnTrack(self);
    meta_clear(self);
    tp->tp_free(self);
    Py_DECREF(tp);
}

static int
meta_init(PyObject *self, PyObject *args, PyObject *kwds)
{
    PyObject *data = NULL;
    if (!PyArg_ParseTuple(args, "|O", &data)) {
        return -1;
    }
    if (data == NULL) {
        data = PyDict_New();
        if (data == NULL) {
            return -1;
        }
    }
    else {
        Py_INCREF(data);
    }
    Py_XSETREF(((MetaObject *)self)->data, data);
    return 0;
}

static PyType_Slot base_slots[] = {
    {Py_tp_init, meta_init},
    {Py_tp_new, PyType_GenericNew},
    {Py_tp_dealloc, meta_dealloc},
    {Py_tp_traverse, meta_traverse},
    {Py_tp_clear, meta_clear},
    {0, NULL},
};

static PyType_Spec base_spec = {
    "t_specmeta.Base", sizeof(MetaObject), 0,
    Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE | Py_TPFLAGS_HAVE_GC, base_slots,
};

static PyObject *
kv_getitem(PyObject *self, PyObject *key)
{
    return PyObject_GetItem(((MetaObject *)self)->data, key);
}

static Py_ssize_t
kv_len(PyObject *self)
{
    return PyObject_Length(((MetaObject *)self)->data);
}

static PyObject *
kv_iter(PyObject *self)
{
    return PyObject_GetIter(((MetaObject *)self)->data);
}

static PyType_Slot kv_slots[] = {
    {Py_mp_subscript, kv_getitem},
    {Py_mp_length, kv_len},
    {Py_tp_iter, kv_iter},
    {Py_tp_traverse, meta_traverse},
    {Py_tp_clear, meta_clear},
    {0, NULL},
};

static PyType_Spec kv_spec = {
    "t_specmeta.KeyValue", 0, 0,
    Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE | Py_TPFLAGS_HAVE_GC, kv_slots,
};

/* make(how, bases[, metaclass]): a KeyValue type over `bases` through one creation function
   (the metaclass only for "metaclass"). */
static PyObject *
make(PyObject *module, PyObject *args)
{
    const char *how;
    PyObject *bases;
    PyObject *meta = NULL;
    if (!PyArg_ParseTuple(args, "sO|O!", &how, &bases, &PyType_Type, &meta)) {
        return NULL;
    }
    if (strcmp(how, "with_bases") == 0) {
        return PyType_FromSpecWithBases(&kv_spec, bases);
    }
    if (strcmp(how, "module_and_spec") == 0) {
        return PyType_FromModuleAndSpec(module, &kv_spec, bases);
    }
    if (strcmp(how, "metaclass") == 0) {
        return PyType_FromMetaclass((PyTypeObject *)meta, module, &kv_spec, bases);
    }
    PyErr_SetString(PyExc_ValueError, how);
    return NULL;
}

static PyMethodDef methods[] = {
    {"make", make, METH_VARARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static int
exec_module(PyObject *module)
{
    PyObject *base = PyType_FromModuleAndSpec(module, &base_spec, NULL);
    if (base == NULL) {
        return -1;
    }
    return PyModule_Add(module, "Base", base);
}

static PyModuleDef_Slot module_slots[] = {
    {Py_mod_exec, exec_module},
    {0, NULL},
};

static struct PyModuleDef moduledef = {
    PyModuleDef_HEAD_INIT, "t_specmeta", NULL, 0, methods, module_slots,
};

PyMODINIT_FUNC
PyInit_t_specmeta(void)
{
    return PyModuleDef_Init(&moduledef);
}
