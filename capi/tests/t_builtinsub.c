/* C subclasses of builtin types with extra C fields: float (allocated with tp_alloc and filled
   through PyFloatObject.ob_fval, as numpy's scalars do), tuple (a structseq-like record) and
   dict (a counting dict overriding mp_ass_subscript). */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stddef.h>

/* ---- float subclass ---- */

typedef struct {
    PyFloatObject base;
    int unit;
} MeasureObject;

static PyTypeObject Measure_Type;

static PyObject *
measure_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    double value = 0.0;
    int unit = 0;
    static char *kwlist[] = {"value", "unit", NULL};
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "|di:Measure", kwlist, &value, &unit)) {
        return NULL;
    }
    MeasureObject *self = (MeasureObject *)type->tp_alloc(type, 0);
    if (self == NULL) {
        return NULL;
    }
    self->base.ob_fval = value;
    self->unit = unit;
    return (PyObject *)self;
}

static PyObject *
measure_repr(PyObject *op)
{
    MeasureObject *self = (MeasureObject *)op;
    PyObject *value = PyFloat_FromDouble(PyFloat_AS_DOUBLE(op));
    if (value == NULL) {
        return NULL;
    }
    PyObject *result = PyUnicode_FromFormat("Measure(%R, unit=%d)", value, self->unit);
    Py_DECREF(value);
    return result;
}

static PyMemberDef measure_members[] = {
    {"unit", Py_T_INT, offsetof(MeasureObject, unit), Py_READONLY, NULL},
    {NULL}
};

static PyTypeObject Measure_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_builtinsub.Measure",
    .tp_basicsize = sizeof(MeasureObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_new = measure_new,
    .tp_repr = measure_repr,
    .tp_members = measure_members,
};

/* ---- tuple subclass ---- */

typedef struct {
    PyTupleObject base;
} PairObject;

static PyObject *
pair_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    PyObject *first, *second;
    if (!PyArg_ParseTuple(args, "OO:Pair", &first, &second)) {
        return NULL;
    }
    PyObject *self = type->tp_alloc(type, 2);
    if (self == NULL) {
        return NULL;
    }
    PyTuple_SET_ITEM(self, 0, Py_NewRef(first));
    PyTuple_SET_ITEM(self, 1, Py_NewRef(second));
    return self;
}

static PyObject *
pair_get_first(PyObject *op, void *closure)
{
    return Py_NewRef(PyTuple_GET_ITEM(op, 0));
}

static PyObject *
pair_swapped(PyObject *op, PyObject *Py_UNUSED(ignored))
{
    return PyObject_CallFunction((PyObject *)Py_TYPE(op), "OO", PyTuple_GET_ITEM(op, 1),
                                 PyTuple_GET_ITEM(op, 0));
}

static PyGetSetDef pair_getset[] = {
    {"first", pair_get_first, NULL, NULL, NULL},
    {NULL}
};

static PyMethodDef pair_methods[] = {
    {"swapped", pair_swapped, METH_NOARGS, NULL},
    {NULL}
};

static PyTypeObject Pair_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_builtinsub.Pair",
    .tp_basicsize = offsetof(PyTupleObject, ob_item),
    .tp_itemsize = sizeof(PyObject *),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_new = pair_new,
    .tp_getset = pair_getset,
    .tp_methods = pair_methods,
};

/* ---- dict subclass ---- */

typedef struct {
    PyDictObject base;
    long writes;
} CountingDictObject;

static int
counting_ass(PyObject *op, PyObject *key, PyObject *value)
{
    ((CountingDictObject *)op)->writes++;
    return PyDict_Type.tp_as_mapping->mp_ass_subscript(op, key, value);
}

static PyMappingMethods counting_as_mapping = {
    .mp_ass_subscript = counting_ass,
};

static PyObject *
counting_writes(PyObject *op, PyObject *Py_UNUSED(ignored))
{
    return PyLong_FromLong(((CountingDictObject *)op)->writes);
}

static PyMethodDef counting_methods[] = {
    {"writes", counting_writes, METH_NOARGS, NULL},
    {NULL}
};

static PyTypeObject CountingDict_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_builtinsub.CountingDict",
    .tp_basicsize = sizeof(CountingDictObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_as_mapping = &counting_as_mapping,
    .tp_methods = counting_methods,
};

static PyObject *
inspect(PyObject *module, PyObject *obj)
{
    PyObject *result = NULL;
    if (PyFloat_Check(obj)) {
        result = Py_BuildValue("(sdii)", "float", PyFloat_AsDouble(obj), PyFloat_CheckExact(obj),
                               PyObject_TypeCheck(obj, &Measure_Type));
    }
    else if (PyTuple_Check(obj)) {
        result = Py_BuildValue("(snOi)", "tuple", PyTuple_GET_SIZE(obj), PyTuple_GetItem(obj, 1),
                               PyTuple_CheckExact(obj));
    }
    else if (PyDict_Check(obj)) {
        PyObject *items = PyDict_Items(obj);
        if (items != NULL && PyList_Sort(items) == 0) {
            result = Py_BuildValue("(snOi)", "dict", PyDict_Size(obj), items,
                                   PyDict_CheckExact(obj));
        }
        Py_XDECREF(items);
    }
    else {
        result = Py_NewRef(Py_None);
    }
    return result;
}

static PyMethodDef module_methods[] = {
    {"inspect", inspect, METH_O, NULL},
    {NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_builtinsub", NULL, -1, module_methods,
};

PyMODINIT_FUNC
PyInit_t_builtinsub(void)
{
    Measure_Type.tp_base = &PyFloat_Type;
    Pair_Type.tp_base = &PyTuple_Type;
    CountingDict_Type.tp_base = &PyDict_Type;
    if (PyType_Ready(&Measure_Type) < 0 || PyType_Ready(&Pair_Type) < 0 ||
        PyType_Ready(&CountingDict_Type) < 0) {
        return NULL;
    }
    PyObject *module = PyModule_Create(&module_def);
    if (module == NULL) {
        return NULL;
    }
    if (PyModule_AddObjectRef(module, "Measure", (PyObject *)&Measure_Type) < 0 ||
        PyModule_AddObjectRef(module, "Pair", (PyObject *)&Pair_Type) < 0 ||
        PyModule_AddObjectRef(module, "CountingDict", (PyObject *)&CountingDict_Type) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    return module;
}
