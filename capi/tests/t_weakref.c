/* Weak references to instances of C types (tp_weaklistoffset and Py_TPFLAGS_MANAGED_WEAKREF),
   from Python (weakref.ref, WeakValueDictionary) and from C (PyWeakref_NewRef with a callback,
   PyWeakref_GetRef, PyObject_ClearWeakRefs in tp_dealloc). */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stddef.h>

typedef struct {
    PyObject_HEAD
    PyObject *weakreflist;
    long id;
} NodeObject;

static PyObject *
node_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    long id = 0;
    if (!PyArg_ParseTuple(args, "l:Node", &id)) {
        return NULL;
    }
    NodeObject *self = (NodeObject *)type->tp_alloc(type, 0);
    if (self != NULL) {
        self->weakreflist = NULL;
        self->id = id;
    }
    return (PyObject *)self;
}

static void
node_dealloc(PyObject *op)
{
    NodeObject *self = (NodeObject *)op;
    if (self->weakreflist != NULL) {
        PyObject_ClearWeakRefs(op);
    }
    Py_TYPE(op)->tp_free(op);
}

static PyObject *
node_repr(PyObject *op)
{
    return PyUnicode_FromFormat("Node(%ld)", ((NodeObject *)op)->id);
}

static PyTypeObject Node_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_weakref.Node",
    .tp_basicsize = sizeof(NodeObject),
    .tp_dealloc = node_dealloc,
    .tp_repr = node_repr,
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_weaklistoffset = offsetof(NodeObject, weakreflist),
    .tp_new = node_new,
};

typedef struct {
    PyObject_HEAD
    long id;
} LeafObject;

static PyObject *
leaf_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    LeafObject *self = (LeafObject *)PyType_GenericAlloc(type, 0);
    if (self != NULL) {
        self->id = 9;
    }
    return (PyObject *)self;
}

static void
leaf_dealloc(PyObject *op)
{
    PyTypeObject *type = Py_TYPE(op);
    PyObject_GC_UnTrack(op);
    PyObject_ClearWeakRefs(op);
    type->tp_free(op);
    Py_DECREF(type);
}

static int
leaf_traverse(PyObject *op, visitproc visit, void *arg)
{
    Py_VISIT(Py_TYPE(op));
    return 0;
}

static PyType_Slot leaf_slots[] = {
    {Py_tp_new, leaf_new},
    {Py_tp_dealloc, leaf_dealloc},
    {Py_tp_traverse, leaf_traverse},
    {0, NULL}
};

static PyType_Spec leaf_spec = {
    "t_weakref.Leaf", sizeof(LeafObject), 0,
    Py_TPFLAGS_DEFAULT | Py_TPFLAGS_HAVE_GC | Py_TPFLAGS_MANAGED_WEAKREF, leaf_slots,
};

static PyObject *callback_log = NULL;

static PyObject *
on_dead(PyObject *module, PyObject *ref)
{
    PyObject *entry = PyUnicode_FromString("callback");
    if (entry == NULL || PyList_Append(callback_log, entry) < 0) {
        Py_XDECREF(entry);
        return NULL;
    }
    Py_DECREF(entry);
    Py_RETURN_NONE;
}

static PyMethodDef on_dead_def = {"on_dead", on_dead, METH_O, NULL};

static PyObject *
make_ref(PyObject *module, PyObject *target)
{
    PyObject *callback = PyCFunction_New(&on_dead_def, NULL);
    if (callback == NULL) {
        return NULL;
    }
    PyObject *ref = PyWeakref_NewRef(target, callback);
    Py_DECREF(callback);
    return ref;
}

static PyObject *
deref(PyObject *module, PyObject *ref)
{
    PyObject *obj;
    int found = PyWeakref_GetRef(ref, &obj);
    if (found < 0) {
        return NULL;
    }
    if (found == 0) {
        return PyUnicode_FromString("<dead>");
    }
    return obj;
}

static PyObject *
log_of(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    return Py_NewRef(callback_log);
}

static PyMethodDef methods[] = {
    {"make_ref", make_ref, METH_O, NULL},
    {"deref", deref, METH_O, NULL},
    {"log", log_of, METH_NOARGS, NULL},
    {NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_weakref", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_t_weakref(void)
{
    if (PyType_Ready(&Node_Type) < 0) {
        return NULL;
    }
    callback_log = PyList_New(0);
    PyObject *module = callback_log ? PyModule_Create(&module_def) : NULL;
    if (module == NULL) {
        return NULL;
    }
    PyObject *leaf = PyType_FromSpec(&leaf_spec);
    if (leaf == NULL || PyModule_Add(module, "Leaf", leaf) < 0 ||
        PyModule_AddObjectRef(module, "Node", (PyObject *)&Node_Type) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    return module;
}
