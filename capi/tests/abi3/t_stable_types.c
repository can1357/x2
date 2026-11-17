/* A stable-ABI module as PyO3 and Cython (limited API) wheels for CPython 3.11+ ship it:
   limited API 3.11 (Py_TYPE and Py_SIZE read the object header inline), multi-phase
   initialization with module state, heap types from specs (one variable-size), and a module
   definition whose header is what CPython 3.12/3.13 headers write (the 32-bit immortal
   reference count, no ob_flags).  Built once against CPython's own headers and loaded by both
   interpreters (ADR 0078). */

#define Py_LIMITED_API 0x030B0000
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stddef.h>

typedef struct {
    PyObject *counter_type;
    PyObject *vector_type;
    long created;
} module_state;

typedef struct {
    PyObject_HEAD
    long value;
    PyObject *label;
} Counter;

typedef struct {
    PyObject_VAR_HEAD
    long items[1];
} Vector;

static module_state *
state_of_type(PyTypeObject *type)
{
    return (module_state *)PyType_GetModuleState(type);
}

static PyObject *
counter_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    static char *keywords[] = {"value", "label", NULL};
    long value = 0;
    PyObject *label = Py_None;
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "|lO:Counter", keywords, &value, &label)) {
        return NULL;
    }
    allocfunc alloc = (allocfunc)PyType_GetSlot(type, Py_tp_alloc);
    Counter *self = (Counter *)alloc(type, 0);
    if (self == NULL) {
        return NULL;
    }
    self->value = value;
    Py_INCREF(label);
    self->label = label;
    /* Subclasses defined in Python have no module: only direct instances are counted. */
    module_state *state = state_of_type(type);
    if (state == NULL) {
        PyErr_Clear();
    }
    else {
        state->created++;
    }
    return (PyObject *)self;
}

static int
counter_traverse(PyObject *self, visitproc visit, void *arg)
{
    Py_VISIT(((Counter *)self)->label);
    Py_VISIT(Py_TYPE(self));
    return 0;
}

static int
counter_clear(PyObject *self)
{
    Py_CLEAR(((Counter *)self)->label);
    return 0;
}

static void
counter_dealloc(PyObject *self)
{
    PyTypeObject *type = Py_TYPE(self);
    PyObject_GC_UnTrack(self);
    counter_clear(self);
    freefunc free_fn = (freefunc)PyType_GetSlot(type, Py_tp_free);
    free_fn(self);
    Py_DECREF(type);
}

static PyObject *
counter_bump(PyObject *self, PyObject *args)
{
    long by = 1;
    if (!PyArg_ParseTuple(args, "|l:bump", &by)) {
        return NULL;
    }
    ((Counter *)self)->value += by;
    return PyLong_FromLong(((Counter *)self)->value);
}

static PyObject *
counter_get_value(PyObject *self, void *closure)
{
    return PyLong_FromLong(((Counter *)self)->value);
}

static int
counter_set_value(PyObject *self, PyObject *value, void *closure)
{
    if (value == NULL) {
        PyErr_SetString(PyExc_AttributeError, "cannot delete value");
        return -1;
    }
    long number = PyLong_AsLong(value);
    if (number == -1 && PyErr_Occurred()) {
        return -1;
    }
    ((Counter *)self)->value = number;
    return 0;
}

static PyObject *
counter_get_label(PyObject *self, void *closure)
{
    PyObject *label = ((Counter *)self)->label;
    Py_INCREF(label);
    return label;
}

static PyObject *
counter_repr(PyObject *self)
{
    return PyUnicode_FromFormat("<Counter %ld %R>", ((Counter *)self)->value,
                                ((Counter *)self)->label);
}

static PyObject *
counter_richcompare(PyObject *self, PyObject *other, int op)
{
    if (Py_TYPE(other) != Py_TYPE(self) || (op != Py_EQ && op != Py_NE)) {
        Py_RETURN_NOTIMPLEMENTED;
    }
    int equal = ((Counter *)self)->value == ((Counter *)other)->value;
    return PyBool_FromLong(op == Py_EQ ? equal : !equal);
}

static PyMethodDef counter_methods[] = {
    {"bump", counter_bump, METH_VARARGS, "bump(by=1)"},
    {NULL, NULL, 0, NULL},
};

static PyGetSetDef counter_getset[] = {
    {"value", counter_get_value, counter_set_value, "the count", NULL},
    {"label", counter_get_label, NULL, NULL, NULL},
    {NULL, NULL, NULL, NULL, NULL},
};

static PyType_Slot counter_slots[] = {
    {Py_tp_new, counter_new},
    {Py_tp_dealloc, counter_dealloc},
    {Py_tp_traverse, counter_traverse},
    {Py_tp_clear, counter_clear},
    {Py_tp_methods, counter_methods},
    {Py_tp_getset, counter_getset},
    {Py_tp_repr, counter_repr},
    {Py_tp_richcompare, counter_richcompare},
    {Py_tp_doc, "Counter(value=0, label=None)"},
    {0, NULL},
};

static PyType_Spec counter_spec = {
    "t_stable_types.Counter",
    sizeof(Counter),
    0,
    Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE | Py_TPFLAGS_HAVE_GC,
    counter_slots,
};

static PyObject *
vector_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    Py_ssize_t count = PyTuple_Size(args);
    allocfunc alloc = (allocfunc)PyType_GetSlot(type, Py_tp_alloc);
    Vector *self = (Vector *)alloc(type, count);
    if (self == NULL) {
        return NULL;
    }
    for (Py_ssize_t i = 0; i < count; i++) {
        long value = PyLong_AsLong(PyTuple_GetItem(args, i));
        if (value == -1 && PyErr_Occurred()) {
            Py_DECREF(self);
            return NULL;
        }
        self->items[i] = value;
    }
    return (PyObject *)self;
}

static void
vector_dealloc(PyObject *self)
{
    PyTypeObject *type = Py_TYPE(self);
    freefunc free_fn = (freefunc)PyType_GetSlot(type, Py_tp_free);
    free_fn(self);
    Py_DECREF(type);
}

static Py_ssize_t
vector_length(PyObject *self)
{
    return Py_SIZE(self);
}

static PyObject *
vector_item(PyObject *self, Py_ssize_t index)
{
    if (index < 0 || index >= Py_SIZE(self)) {
        PyErr_SetString(PyExc_IndexError, "vector index out of range");
        return NULL;
    }
    return PyLong_FromLong(((Vector *)self)->items[index]);
}

static PyType_Slot vector_slots[] = {
    {Py_tp_new, vector_new},
    {Py_tp_dealloc, vector_dealloc},
    {Py_sq_length, vector_length},
    {Py_sq_item, vector_item},
    {0, NULL},
};

static PyType_Spec vector_spec = {
    "t_stable_types.Vector",
    offsetof(Vector, items),
    sizeof(long),
    Py_TPFLAGS_DEFAULT,
    vector_slots,
};

static PyObject *
created(PyObject *module, PyObject *unused)
{
    module_state *state = (module_state *)PyModule_GetState(module);
    return PyLong_FromLong(state->created);
}

static PyObject *
inspect(PyObject *module, PyObject *arg)
{
    module_state *state = (module_state *)PyModule_GetState(module);
    int is_counter = PyObject_TypeCheck(arg, (PyTypeObject *)state->counter_type);
    int exact = Py_TYPE(arg) == (PyTypeObject *)state->counter_type;
    PyObject *name = PyObject_GetAttrString((PyObject *)Py_TYPE(arg), "__name__");
    if (name == NULL) {
        return NULL;
    }
    PyObject *result = Py_BuildValue("(iiN)", is_counter, exact, name);
    return result;
}

static PyObject *
size_of(PyObject *module, PyObject *arg)
{
    return PyLong_FromSsize_t(Py_SIZE(arg));
}

static PyMethodDef module_methods[] = {
    {"created", created, METH_NOARGS, NULL},
    {"inspect", inspect, METH_O, NULL},
    {"size_of", size_of, METH_O, "Py_SIZE read inline"},
    {NULL, NULL, 0, NULL},
};

static int
module_exec(PyObject *module)
{
    module_state *state = (module_state *)PyModule_GetState(module);
    state->counter_type = PyType_FromModuleAndSpec(module, &counter_spec, NULL);
    if (state->counter_type == NULL) {
        return -1;
    }
    state->vector_type = PyType_FromModuleAndSpec(module, &vector_spec, NULL);
    if (state->vector_type == NULL) {
        return -1;
    }
    if (PyModule_AddObjectRef(module, "Counter", state->counter_type) < 0
        || PyModule_AddObjectRef(module, "Vector", state->vector_type) < 0
        || PyModule_AddStringConstant(module, "STYLE", "multi-phase") < 0) {
        return -1;
    }
    return 0;
}

static int
module_traverse(PyObject *module, visitproc visit, void *arg)
{
    module_state *state = (module_state *)PyModule_GetState(module);
    if (state != NULL) {
        Py_VISIT(state->counter_type);
        Py_VISIT(state->vector_type);
    }
    return 0;
}

static int
module_clear(PyObject *module)
{
    module_state *state = (module_state *)PyModule_GetState(module);
    if (state != NULL) {
        Py_CLEAR(state->counter_type);
        Py_CLEAR(state->vector_type);
    }
    return 0;
}

static PyModuleDef_Slot module_slots[] = {
    {Py_mod_exec, module_exec},
    {0, NULL},
};

/* PyModuleDef_HEAD_INIT of CPython 3.12 and 3.13 on 64-bit hosts: the immortal 32-bit count
   UINT_MAX, no type, no flags. */
static struct PyModuleDef types_module = {
    {{{0xFFFFFFFF}, NULL}, NULL, 0, NULL},
    "t_stable_types",
    NULL,
    sizeof(module_state),
    module_methods,
    module_slots,
    module_traverse,
    module_clear,
    NULL,
};

PyMODINIT_FUNC
PyInit_t_stable_types(void)
{
    return PyModuleDef_Init(&types_module);
}
