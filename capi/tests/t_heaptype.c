/* Heap types from PyType_FromModuleAndSpec / PyType_FromMetaclass with Py_tp_* slots
   (number, sequence, mapping, richcompare, hash, repr, iter, call, getattro, members,
   getsets, managed dict), per-module state reached from methods and slots. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stddef.h>

typedef struct {
    PyObject *counter_type;
    PyObject *bag_type;
    long created;
} module_state;

static struct PyModuleDef module_def;

static module_state *
state_of_type(PyTypeObject *type)
{
    PyObject *module = PyType_GetModuleByDef(type, &module_def);
    return module ? (module_state *)PyModule_GetState(module) : NULL;
}

/* ---- Counter: a heap type with number/sequence/mapping/... slots ---- */

typedef struct {
    PyObject_HEAD
    long value;
    long step;
} CounterObject;

static PyObject *
counter_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    static char *kwlist[] = {"value", "step", NULL};
    long value = 0, step = 1;
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "|ll:Counter", kwlist, &value, &step)) {
        return NULL;
    }
    module_state *state = state_of_type(type);
    if (state == NULL) {
        return NULL;
    }
    allocfunc alloc = (allocfunc)PyType_GetSlot(type, Py_tp_alloc);
    CounterObject *self = (CounterObject *)alloc(type, 0);
    if (self == NULL) {
        return NULL;
    }
    self->value = value;
    self->step = step;
    state->created++;
    return (PyObject *)self;
}

static void
counter_dealloc(PyObject *op)
{
    PyTypeObject *type = Py_TYPE(op);
    PyObject_GC_UnTrack(op);
    freefunc tp_free = (freefunc)PyType_GetSlot(type, Py_tp_free);
    tp_free(op);
    Py_DECREF(type);
}

static int
counter_traverse(PyObject *op, visitproc visit, void *arg)
{
    Py_VISIT(Py_TYPE(op));
    return 0;
}

static PyObject *
counter_repr(PyObject *op)
{
    CounterObject *self = (CounterObject *)op;
    return PyUnicode_FromFormat("%s(%ld, step=%ld)", _PyType_Name(Py_TYPE(op)), self->value,
                                self->step);
}

static PyObject *
counter_next(PyObject *op)
{
    CounterObject *self = (CounterObject *)op;
    if (self->value >= 10) {
        PyErr_SetNone(PyExc_StopIteration);
        return NULL;
    }
    self->value += self->step;
    return PyLong_FromLong(self->value);
}

static PyObject *
counter_add(PyObject *a, PyObject *b)
{
    PyTypeObject *type = Py_TYPE(a);
    if (!PyLong_Check(b) || PyType_GetSlot(type, Py_nb_add) != (void *)counter_add) {
        Py_RETURN_NOTIMPLEMENTED;
    }
    long n = PyLong_AsLong(b);
    if (n == -1 && PyErr_Occurred()) {
        return NULL;
    }
    PyObject *args = Py_BuildValue("(ll)", ((CounterObject *)a)->value + n,
                                   ((CounterObject *)a)->step);
    if (args == NULL) {
        return NULL;
    }
    PyObject *result = PyObject_Call((PyObject *)type, args, NULL);
    Py_DECREF(args);
    return result;
}

static PyObject *
counter_int(PyObject *op)
{
    return PyLong_FromLong(((CounterObject *)op)->value);
}

static PyObject *
counter_float(PyObject *op)
{
    return PyFloat_FromDouble(((CounterObject *)op)->value + 0.5);
}

static Py_ssize_t
counter_len(PyObject *op)
{
    CounterObject *self = (CounterObject *)op;
    return self->value < 0 ? 0 : self->value;
}

static PyObject *
counter_item(PyObject *op, Py_ssize_t i)
{
    CounterObject *self = (CounterObject *)op;
    if (i < 0 || i >= self->value) {
        PyErr_SetString(PyExc_IndexError, "Counter index out of range");
        return NULL;
    }
    return PyLong_FromSsize_t(i * self->step);
}

static PyObject *
counter_richcompare(PyObject *a, PyObject *b, int op)
{
    if (!PyLong_Check(b)) {
        Py_RETURN_NOTIMPLEMENTED;
    }
    long n = PyLong_AsLong(b);
    if (n == -1 && PyErr_Occurred()) {
        return NULL;
    }
    Py_RETURN_RICHCOMPARE(((CounterObject *)a)->value, n, op);
}

static Py_hash_t
counter_hash(PyObject *op)
{
    return (Py_hash_t)((CounterObject *)op)->value + 1000;
}

static PyObject *
counter_call(PyObject *op, PyObject *args, PyObject *kwargs)
{
    return Py_BuildValue("(sOO)", "called", args, kwargs ? kwargs : Py_None);
}

static PyObject *
counter_get_double(PyObject *op, void *closure)
{
    return PyLong_FromLong(((CounterObject *)op)->value * 2);
}

static PyObject *
counter_created(PyObject *self, PyTypeObject *defining_class, PyObject *const *args,
                Py_ssize_t nargs, PyObject *kwnames)
{
    if (nargs || kwnames) {
        PyErr_SetString(PyExc_TypeError, "created() takes no arguments");
        return NULL;
    }
    module_state *state = (module_state *)PyType_GetModuleState(defining_class);
    if (state == NULL) {
        return NULL;
    }
    return PyLong_FromLong(state->created);
}

static PyMemberDef counter_members[] = {
    {"value", Py_T_LONG, offsetof(CounterObject, value), 0, "current value"},
    {"step", Py_T_LONG, offsetof(CounterObject, step), Py_READONLY, "increment"},
    {NULL}
};

static PyGetSetDef counter_getset[] = {
    {"double", counter_get_double, NULL, NULL, NULL},
    {NULL}
};

static PyMethodDef counter_methods[] = {
    {"created", (PyCFunction)(void (*)(void))counter_created,
     METH_METHOD | METH_FASTCALL | METH_KEYWORDS, "instances created by this module"},
    {NULL}
};

static PyType_Slot counter_slots[] = {
    {Py_tp_new, counter_new},
    {Py_tp_dealloc, counter_dealloc},
    {Py_tp_traverse, counter_traverse},
    {Py_tp_repr, counter_repr},
    {Py_tp_iter, PyObject_SelfIter},
    {Py_tp_iternext, counter_next},
    {Py_tp_richcompare, counter_richcompare},
    {Py_tp_hash, counter_hash},
    {Py_tp_call, counter_call},
    {Py_tp_members, counter_members},
    {Py_tp_getset, counter_getset},
    {Py_tp_methods, counter_methods},
    {Py_tp_doc, "Counter(value=0, step=1)\n--\n\nA counting iterator."},
    {Py_nb_add, counter_add},
    {Py_nb_int, counter_int},
    {Py_nb_float, counter_float},
    {Py_sq_length, counter_len},
    {Py_sq_item, counter_item},
    {0, NULL},
};

static PyType_Spec counter_spec = {
    .name = "t_heaptype.Counter",
    .basicsize = sizeof(CounterObject),
    .flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE | Py_TPFLAGS_HAVE_GC,
    .slots = counter_slots,
};

/* ---- Bag: managed __dict__, mapping slots, tp_getattro override ---- */

typedef struct {
    PyObject_HEAD
    PyObject *items;
} BagObject;

static PyObject *
bag_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    BagObject *self = (BagObject *)PyType_GenericAlloc(type, 0);
    if (self == NULL) {
        return NULL;
    }
    self->items = PyDict_New();
    if (self->items == NULL) {
        Py_DECREF(self);
        return NULL;
    }
    return (PyObject *)self;
}

static int
bag_traverse(PyObject *op, visitproc visit, void *arg)
{
    Py_VISIT(((BagObject *)op)->items);
    Py_VISIT(Py_TYPE(op));
    return PyObject_VisitManagedDict(op, visit, arg);
}

static int
bag_clear(PyObject *op)
{
    Py_CLEAR(((BagObject *)op)->items);
    PyObject_ClearManagedDict(op);
    return 0;
}

static void
bag_dealloc(PyObject *op)
{
    PyTypeObject *type = Py_TYPE(op);
    PyObject_GC_UnTrack(op);
    bag_clear(op);
    type->tp_free(op);
    Py_DECREF(type);
}

static Py_ssize_t
bag_length(PyObject *op)
{
    return PyDict_Size(((BagObject *)op)->items);
}

static PyObject *
bag_subscript(PyObject *op, PyObject *key)
{
    PyObject *value;
    int found = PyDict_GetItemRef(((BagObject *)op)->items, key, &value);
    if (found < 0) {
        return NULL;
    }
    if (found == 0) {
        return PyLong_FromLong(0);
    }
    return value;
}

static int
bag_ass_subscript(PyObject *op, PyObject *key, PyObject *value)
{
    BagObject *self = (BagObject *)op;
    if (value == NULL) {
        return PyDict_DelItem(self->items, key);
    }
    return PyDict_SetItem(self->items, key, value);
}

static PyObject *
bag_getattro(PyObject *op, PyObject *name)
{
    PyObject *result = PyObject_GenericGetAttr(op, name);
    if (result == NULL && PyErr_ExceptionMatches(PyExc_AttributeError)) {
        PyErr_Clear();
        return PyUnicode_FromFormat("<missing %U>", name);
    }
    return result;
}

static PyObject *
bag_keys(PyObject *op, PyObject *Py_UNUSED(ignored))
{
    PyObject *keys = PyDict_Keys(((BagObject *)op)->items);
    if (keys != NULL && PyList_Sort(keys) < 0) {
        Py_CLEAR(keys);
    }
    return keys;
}

static PyMethodDef bag_methods[] = {
    {"keys", bag_keys, METH_NOARGS, NULL},
    {NULL}
};

static PyType_Slot bag_slots[] = {
    {Py_tp_new, bag_new},
    {Py_tp_dealloc, bag_dealloc},
    {Py_tp_traverse, bag_traverse},
    {Py_tp_clear, bag_clear},
    {Py_tp_getattro, bag_getattro},
    {Py_tp_methods, bag_methods},
    {Py_mp_length, bag_length},
    {Py_mp_subscript, bag_subscript},
    {Py_mp_ass_subscript, bag_ass_subscript},
    {0, NULL},
};

static PyType_Spec bag_spec = {
    .name = "t_heaptype.Bag",
    .basicsize = sizeof(BagObject),
    .flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_HAVE_GC | Py_TPFLAGS_MANAGED_DICT |
             Py_TPFLAGS_IMMUTABLETYPE,
    .slots = bag_slots,
};

/* ---- module ---- */

static int
module_exec(PyObject *module)
{
    module_state *state = (module_state *)PyModule_GetState(module);
    state->created = 0;
    state->counter_type = PyType_FromModuleAndSpec(module, &counter_spec, NULL);
    if (state->counter_type == NULL) {
        return -1;
    }
    if (PyModule_AddType(module, (PyTypeObject *)state->counter_type) < 0) {
        return -1;
    }
    state->bag_type = PyType_FromMetaclass(NULL, module, &bag_spec, NULL);
    if (state->bag_type == NULL) {
        return -1;
    }
    return PyModule_AddType(module, (PyTypeObject *)state->bag_type);
}

static int
module_traverse(PyObject *module, visitproc visit, void *arg)
{
    module_state *state = (module_state *)PyModule_GetState(module);
    Py_VISIT(state->counter_type);
    Py_VISIT(state->bag_type);
    return 0;
}

static int
module_clear(PyObject *module)
{
    module_state *state = (module_state *)PyModule_GetState(module);
    Py_CLEAR(state->counter_type);
    Py_CLEAR(state->bag_type);
    return 0;
}

static PyObject *
created(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    return PyLong_FromLong(((module_state *)PyModule_GetState(module))->created);
}

static PyMethodDef module_methods[] = {
    {"created", created, METH_NOARGS, NULL},
    {NULL}
};

static PyModuleDef_Slot module_slots[] = {
    {Py_mod_exec, module_exec},
    {0, NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT,
    .m_name = "t_heaptype",
    .m_size = sizeof(module_state),
    .m_methods = module_methods,
    .m_slots = module_slots,
    .m_traverse = module_traverse,
    .m_clear = module_clear,
};

PyMODINIT_FUNC
PyInit_t_heaptype(void)
{
    return PyModuleDef_Init(&module_def);
}
