/* tp_finalize (PEP 442) and tp_dealloc ordering: objects log "finalize <id>" and "dealloc <id>";
   an object holding a reference to another finalizes and deallocates before it; tp_finalize
   runs once even when the object resurrects itself; PyObject_CallFinalizerFromDealloc. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static PyObject *log_list = NULL;
static PyObject *resurrected = NULL;

static void
log_event(const char *what, long id)
{
    PyObject *entry = PyUnicode_FromFormat("%s %ld", what, id);
    if (entry == NULL || PyList_Append(log_list, entry) < 0) {
        PyErr_WriteUnraisable(NULL);
    }
    Py_XDECREF(entry);
}

typedef struct {
    PyObject_HEAD
    long id;
    PyObject *child;
    int resurrect;
} ResObject;

static PyTypeObject Res_Type;

static PyObject *
res_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    long id;
    PyObject *child = Py_None;
    int resurrect = 0;
    if (!PyArg_ParseTuple(args, "l|Op:Res", &id, &child, &resurrect)) {
        return NULL;
    }
    ResObject *self = (ResObject *)type->tp_alloc(type, 0);
    if (self != NULL) {
        self->id = id;
        self->child = Py_NewRef(child);
        self->resurrect = resurrect;
    }
    return (PyObject *)self;
}

static void
res_finalize(PyObject *op)
{
    PyObject *exc = PyErr_GetRaisedException();
    ResObject *self = (ResObject *)op;
    log_event("finalize", self->id);
    if (self->resurrect) {
        self->resurrect = 0;
        Py_XSETREF(resurrected, Py_NewRef(op));
    }
    PyErr_SetRaisedException(exc);
}

static void
res_dealloc(PyObject *op)
{
    if (PyObject_CallFinalizerFromDealloc(op) < 0) {
        return;
    }
    ResObject *self = (ResObject *)op;
    log_event("dealloc", self->id);
    Py_CLEAR(self->child);
    Py_TYPE(op)->tp_free(op);
}

static PyTypeObject Res_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_finalize.Res",
    .tp_basicsize = sizeof(ResObject),
    .tp_dealloc = res_dealloc,
    .tp_finalize = res_finalize,
    .tp_flags = Py_TPFLAGS_DEFAULT,
    .tp_new = res_new,
};

static PyObject *
take_log(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    PyObject *copy = PyList_GetSlice(log_list, 0, PyList_GET_SIZE(log_list));
    if (copy != NULL && PyList_SetSlice(log_list, 0, PyList_GET_SIZE(log_list), NULL) < 0) {
        Py_CLEAR(copy);
    }
    return copy;
}

static PyObject *
drop_resurrected(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    Py_CLEAR(resurrected);
    Py_RETURN_NONE;
}

static PyObject *
c_owned(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    /* An object created and released by C only: deallocated synchronously in both runtimes. */
    PyObject *args = Py_BuildValue("(l)", 100L);
    if (args == NULL) {
        return NULL;
    }
    PyObject *obj = PyObject_Call((PyObject *)&Res_Type, args, NULL);
    Py_DECREF(args);
    if (obj == NULL) {
        return NULL;
    }
    log_event("created", 100);
    Py_DECREF(obj);
    log_event("after decref", 100);
    return take_log(module, NULL);
}

static PyMethodDef methods[] = {
    {"take_log", take_log, METH_NOARGS, NULL},
    {"drop_resurrected", drop_resurrected, METH_NOARGS, NULL},
    {"c_owned", c_owned, METH_NOARGS, NULL},
    {NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_finalize", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_t_finalize(void)
{
    if (PyType_Ready(&Res_Type) < 0) {
        return NULL;
    }
    log_list = PyList_New(0);
    PyObject *module = log_list ? PyModule_Create(&module_def) : NULL;
    if (module != NULL && PyModule_AddObjectRef(module, "Res", (PyObject *)&Res_Type) < 0) {
        Py_CLEAR(module);
    }
    return module;
}
