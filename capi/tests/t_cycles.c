/* Reference cycles through C extension objects (tp_traverse/tp_clear): a cycle C object ->
   Python list -> C object is freed by gc.collect() and its tp_dealloc runs; C-only members of
   a cycle are freed too; an external C reference keeps a cycle alive; a Python __del__ on the
   cycle runs once before the cycle is freed; Python subclasses with a __dict__ take part. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static long deallocs = 0;
static long clears = 0;
static PyObject *kept = NULL;

typedef struct {
    PyObject_HEAD
    PyObject *ref;
    long id;
} NodeObject;

static PyTypeObject Node_Type;

static PyObject *
node_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    long id = 0;
    if (!PyArg_ParseTuple(args, "|l:Node", &id)) {
        return NULL;
    }
    NodeObject *self = (NodeObject *)type->tp_alloc(type, 0);
    if (self != NULL) {
        self->ref = NULL;
        self->id = id;
    }
    return (PyObject *)self;
}

static int
node_traverse(PyObject *op, visitproc visit, void *arg)
{
    NodeObject *self = (NodeObject *)op;
    Py_VISIT(self->ref);
    return 0;
}

static int
node_clear(PyObject *op)
{
    NodeObject *self = (NodeObject *)op;
    if (self->ref != NULL) {
        clears++;
    }
    Py_CLEAR(self->ref);
    return 0;
}

static void
node_dealloc(PyObject *op)
{
    PyObject_GC_UnTrack(op);
    (void)node_clear(op);
    deallocs++;
    Py_TYPE(op)->tp_free(op);
}

static PyObject *
node_get_ref(PyObject *op, void *Py_UNUSED(closure))
{
    NodeObject *self = (NodeObject *)op;
    return Py_NewRef(self->ref != NULL ? self->ref : Py_None);
}

static int
node_set_ref(PyObject *op, PyObject *value, void *Py_UNUSED(closure))
{
    NodeObject *self = (NodeObject *)op;
    Py_XSETREF(self->ref, value == Py_None ? NULL : Py_XNewRef(value));
    return 0;
}

static PyGetSetDef node_getset[] = {
    {"ref", node_get_ref, node_set_ref, NULL, NULL},
    {NULL},
};

static PyTypeObject Node_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_cycles.Node",
    .tp_basicsize = sizeof(NodeObject),
    .tp_dealloc = node_dealloc,
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_HAVE_GC | Py_TPFLAGS_BASETYPE,
    .tp_traverse = node_traverse,
    .tp_clear = node_clear,
    .tp_getset = node_getset,
    .tp_new = node_new,
};

static PyObject *
stats(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    PyObject *result = Py_BuildValue("(ll)", deallocs, clears);
    deallocs = 0;
    clears = 0;
    return result;
}

static NodeObject *
new_node(long id)
{
    NodeObject *node = PyObject_GC_New(NodeObject, &Node_Type);
    if (node != NULL) {
        node->ref = NULL;
        node->id = id;
        PyObject_GC_Track(node);
    }
    return node;
}

static PyObject *
c_cycle(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    /* a -> b -> [a]: built and dropped by C; b never crosses into Python. */
    NodeObject *a = new_node(1);
    NodeObject *b = new_node(2);
    PyObject *list = PyList_New(1);
    if (a == NULL || b == NULL || list == NULL) {
        Py_XDECREF(a);
        Py_XDECREF(b);
        Py_XDECREF(list);
        return NULL;
    }
    PyList_SET_ITEM(list, 0, Py_NewRef(a));
    a->ref = (PyObject *)b;
    b->ref = list;
    Py_DECREF(a);
    Py_RETURN_NONE;
}

static PyObject *
c_self_cycle(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    /* a -> a, C only: never crosses into Python. */
    NodeObject *a = new_node(3);
    if (a == NULL) {
        return NULL;
    }
    a->ref = Py_NewRef(a);
    Py_DECREF(a);
    Py_RETURN_NONE;
}

static PyObject *
keep(PyObject *module, PyObject *obj)
{
    Py_XSETREF(kept, Py_NewRef(obj));
    Py_RETURN_NONE;
}

static PyObject *
unkeep(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    Py_CLEAR(kept);
    Py_RETURN_NONE;
}

static PyObject *
ref_id(PyObject *module, PyObject *obj)
{
    /* The id of the node `obj.ref` points at (C read, no crossing of the referent's type). */
    if (!PyObject_TypeCheck(obj, &Node_Type)) {
        PyErr_SetString(PyExc_TypeError, "a Node");
        return NULL;
    }
    PyObject *ref = ((NodeObject *)obj)->ref;
    if (ref == NULL || !PyObject_TypeCheck(ref, &Node_Type)) {
        Py_RETURN_NONE;
    }
    return PyLong_FromLong(((NodeObject *)ref)->id);
}

static PyObject *
tuple_depth(PyObject *module, PyObject *obj)
{
    /* Walks a chain of nested 1-tuples with PyTuple_GET_ITEM: every level gets a C object that
       the level above owns, so the whole chain dies together once Python drops it. */
    long depth = 0;
    while (PyTuple_Check(obj) && PyTuple_GET_SIZE(obj) == 1) {
        obj = PyTuple_GET_ITEM(obj, 0);
        depth++;
    }
    return PyLong_FromLong(depth);
}

static PyMethodDef methods[] = {
    {"tuple_depth", tuple_depth, METH_O, NULL},
    {"stats", stats, METH_NOARGS, NULL},
    {"c_cycle", c_cycle, METH_NOARGS, NULL},
    {"c_self_cycle", c_self_cycle, METH_NOARGS, NULL},
    {"keep", keep, METH_O, NULL},
    {"unkeep", unkeep, METH_NOARGS, NULL},
    {"ref_id", ref_id, METH_O, NULL},
    {NULL},
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT,
    .m_name = "t_cycles",
    .m_size = -1,
    .m_methods = methods,
};

PyMODINIT_FUNC
PyInit_t_cycles(void)
{
    if (PyType_Ready(&Node_Type) < 0) {
        return NULL;
    }
    PyObject *module = PyModule_Create(&module_def);
    if (module == NULL) {
        return NULL;
    }
    if (PyModule_AddObjectRef(module, "Node", (PyObject *)&Node_Type) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    return module;
}
