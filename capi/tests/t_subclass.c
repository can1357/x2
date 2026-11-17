/* Subclassing in both directions: Python classes derived from a C type (overriding dunders
   that C code then reaches through slots and the abstract API), and classes created from C
   whose bases are Python classes (type() call and PyType_FromSpecWithBases). */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stddef.h>

typedef struct {
    PyObject_HEAD
    long count;
} BaseObject;

static PyObject *
base_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    BaseObject *self = (BaseObject *)type->tp_alloc(type, 0);
    if (self != NULL) {
        self->count = 0;
    }
    return (PyObject *)self;
}

static int
base_init(PyObject *op, PyObject *args, PyObject *kwargs)
{
    long count = 1;
    static char *kwlist[] = {"count", NULL};
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "|l:Base", kwlist, &count)) {
        return -1;
    }
    ((BaseObject *)op)->count = count;
    return 0;
}

static PyObject *
base_repr(PyObject *op)
{
    return PyUnicode_FromFormat("<%s count=%ld>", Py_TYPE(op)->tp_name, ((BaseObject *)op)->count);
}

static PyObject *
base_describe(PyObject *op, PyObject *Py_UNUSED(ignored))
{
    /* Calls an overridable method through the instance. */
    PyObject *kind = PyObject_CallMethod(op, "kind", NULL);
    if (kind == NULL) {
        return NULL;
    }
    PyObject *result = PyUnicode_FromFormat("%S:%ld", kind, ((BaseObject *)op)->count);
    Py_DECREF(kind);
    return result;
}

static PyObject *
base_kind(PyObject *op, PyObject *Py_UNUSED(ignored))
{
    return PyUnicode_FromString("base");
}

static Py_ssize_t
base_length(PyObject *op)
{
    return ((BaseObject *)op)->count;
}

static PyObject *
base_add(PyObject *a, PyObject *b)
{
    return PyUnicode_FromString("Base.__add__");
}

static PyMemberDef base_members[] = {
    {"count", Py_T_LONG, offsetof(BaseObject, count), 0, NULL},
    {NULL}
};

static PyMethodDef base_methods[] = {
    {"describe", base_describe, METH_NOARGS, NULL},
    {"kind", base_kind, METH_NOARGS, NULL},
    {NULL}
};

static PySequenceMethods base_as_sequence = {.sq_length = base_length};
static PyNumberMethods base_as_number = {.nb_add = base_add};

static PyTypeObject Base_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_subclass.Base",
    .tp_basicsize = sizeof(BaseObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_new = base_new,
    .tp_init = base_init,
    .tp_repr = base_repr,
    .tp_members = base_members,
    .tp_methods = base_methods,
    .tp_as_sequence = &base_as_sequence,
    .tp_as_number = &base_as_number,
};

/* Exercise an object through the C API: slots and abstract protocols. */
static PyObject *
probe(PyObject *module, PyObject *obj)
{
    Py_ssize_t length = PyObject_Length(obj);
    if (length < 0) {
        return NULL;
    }
    PyObject *repr = PyObject_Repr(obj);
    PyObject *sum = repr ? PyNumber_Add(obj, obj) : NULL;
    PyObject *described = sum ? PyObject_CallMethod(obj, "describe", NULL) : NULL;
    int is_base = described ? PyObject_IsInstance(obj, (PyObject *)&Base_Type) : -1;
    PyObject *result = NULL;
    if (is_base >= 0) {
        result = Py_BuildValue("(nOOOis)", length, repr, sum, described, is_base,
                               Py_TYPE(obj)->tp_name);
    }
    Py_XDECREF(repr);
    Py_XDECREF(sum);
    Py_XDECREF(described);
    return result;
}

static PyObject *
type_slot_len(PyObject *module, PyObject *obj)
{
    lenfunc len = Py_TYPE(obj)->tp_as_sequence ? Py_TYPE(obj)->tp_as_sequence->sq_length : NULL;
    if (len == NULL) {
        Py_RETURN_NONE;
    }
    return PyLong_FromSsize_t(len(obj));
}

static PyObject *
make_class_with_type(PyObject *module, PyObject *base)
{
    /* class Made(base): def extra(self): return "extra"; kind = "made" */
    PyObject *namespace = Py_BuildValue("{s:s}", "kind_attr", "made");
    if (namespace == NULL) {
        return NULL;
    }
    PyObject *cls = PyObject_CallFunction((PyObject *)&PyType_Type, "s(O)O", "Made", base, namespace);
    Py_DECREF(namespace);
    return cls;
}


static PyObject *
spec_kind(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    return PyUnicode_FromString("from C spec subclass");
}

static PyMethodDef spec_methods[] = {
    {"kind", spec_kind, METH_NOARGS, NULL},
    {NULL}
};

static PyType_Slot spec_slots[] = {
    {Py_tp_methods, spec_methods},
    {0, NULL}
};

static PyType_Spec spec_on_python_base = {
    .name = "t_subclass.FromSpec",
    .basicsize = 0,
    .flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .slots = spec_slots,
};

static PyObject *
make_class_from_spec(PyObject *module, PyObject *base)
{
    return PyType_FromSpecWithBases(&spec_on_python_base, base);
}

static PyMethodDef module_methods[] = {
    {"probe", probe, METH_O, NULL},
    {"type_slot_len", type_slot_len, METH_O, NULL},
    {"make_class_with_type", make_class_with_type, METH_O, NULL},
    {"make_class_from_spec", make_class_from_spec, METH_O, NULL},
    {NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_subclass", NULL, -1, module_methods,
};

PyMODINIT_FUNC
PyInit_t_subclass(void)
{
    if (PyType_Ready(&Base_Type) < 0) {
        return NULL;
    }
    PyObject *module = PyModule_Create(&module_def);
    if (module != NULL && PyModule_AddObjectRef(module, "Base", (PyObject *)&Base_Type) < 0) {
        Py_CLEAR(module);
    }
    return module;
}
