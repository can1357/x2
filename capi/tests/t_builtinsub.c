/* C subclasses of builtin types with extra C fields: float (allocated with tp_alloc and filled
   through PyFloatObject.ob_fval, as numpy's scalars do), tuple (a structseq-like record), dict
   (a counting dict overriding mp_ass_subscript) and ValueError (its own tp_new calls
   PyExc_ValueError->tp_new(subtype, ...), as PyO3's `#[pyclass(extends=PyValueError)]` does).

   The base type's C slots run the base's own implementation on a subtype that overrides the
   method: an Exception subclass whose tp_new/tp_init call PyExc_Exception's (psycopg2's
   Error), a property subclass whose tp_descr_get calls PyProperty_Type's (pybind11's
   static_property), and a datetime subclass whose tp_new calls the capsule's DateTimeType's
   while a Python subclass overrides __new__ (pandas' _NaT/NaTType), and a spec type over
   datetime whose own read-only `_year` must not hide the base's storage (pandas'
   _Timestamp), and a weakref.ref subclass whose tp_new calls _PyWeakref_RefType's
   (gevent's Cython ValuedWeakRef).  Python subclasses of C types are collected once their
   instances are gone, also when the class object reached C code, and an instance that is
   garbage together with its class still type-checks against its C base in its tp_dealloc
   (greenlet's green_dealloc).  A spec type without
   Py_tp_new inherits object's, so object.__new__(PythonSubclass) is safe (zope.interface's
   _ImmutableDeclaration); one with its own tp_new is not. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <datetime.h>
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

/* ---- ValueError subclass ---- */

typedef struct {
    PyBaseExceptionObject base;
    int code;
} FailureObject;

static PyObject *
failure_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    int code;
    PyObject *message;
    static char *kwlist[] = {"code", "message", NULL};
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "iU:Failure", kwlist, &code, &message)) {
        return NULL;
    }
    /* The base type's constructor for this subtype: it must not call Failure's own __new__
       (this function) again. */
    PyObject *base_args = PyTuple_Pack(1, message);
    if (base_args == NULL) {
        return NULL;
    }
    PyObject *self = ((PyTypeObject *)PyExc_ValueError)->tp_new(type, base_args, NULL);
    Py_DECREF(base_args);
    if (self == NULL) {
        return NULL;
    }
    ((FailureObject *)self)->code = code;
    return self;
}

static PyMemberDef failure_members[] = {
    {"code", Py_T_INT, offsetof(FailureObject, code), Py_READONLY, NULL},
    {NULL}
};

static PyTypeObject Failure_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_builtinsub.Failure",
    .tp_basicsize = sizeof(FailureObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_new = failure_new,
    .tp_members = failure_members,
};

/* ---- Exception subclass calling Exception's tp_new and tp_init ---- */

typedef struct {
    PyBaseExceptionObject base;
    int inits;
} ErrorObject;

static PyObject *
error_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    PyObject *self = ((PyTypeObject *)PyExc_Exception)->tp_new(type, args, kwargs);
    if (self != NULL) {
        ((ErrorObject *)self)->inits = 0;
    }
    return self;
}

static int
error_init(PyObject *self, PyObject *args, PyObject *kwargs)
{
    if (((PyTypeObject *)PyExc_Exception)->tp_init(self, args, kwargs) < 0) {
        return -1;
    }
    ((ErrorObject *)self)->inits++;
    return 0;
}

static PyMemberDef error_members[] = {
    {"inits", Py_T_INT, offsetof(ErrorObject, inits), Py_READONLY, NULL},
    {NULL}
};

static PyTypeObject Error_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_builtinsub.Error",
    .tp_basicsize = sizeof(ErrorObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_new = error_new,
    .tp_init = error_init,
    .tp_members = error_members,
};

/* ---- property subclass whose __get__ passes the owner class as the instance ---- */

static PyObject *
static_property_get(PyObject *self, PyObject *obj, PyObject *cls)
{
    PyObject *owner = cls != NULL ? cls : (PyObject *)Py_TYPE(obj);
    return PyProperty_Type.tp_descr_get(self, owner, owner);
}

static PyTypeObject StaticProperty_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_builtinsub.static_property",
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_descr_get = static_property_get,
};

/* ---- datetime subclass whose tp_new calls the base's ---- */

typedef struct {
    PyDateTime_DateTime base;
    int tag;
} StampObject;

static PyObject *
stamp_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    int year, month, day;
    if (!PyArg_ParseTuple(args, "iii:Stamp", &year, &month, &day)) {
        return NULL;
    }
    PyObject *base_args = Py_BuildValue("(iii)", year, month, day);
    if (base_args == NULL) {
        return NULL;
    }
    PyObject *self = PyDateTimeAPI->DateTimeType->tp_new(type, base_args, NULL);
    Py_DECREF(base_args);
    if (self != NULL) {
        ((StampObject *)self)->tag = year * 10000 + month * 100 + day;
    }
    return self;
}

static PyMemberDef stamp_members[] = {
    {"tag", Py_T_INT, offsetof(StampObject, tag), Py_READONLY, NULL},
    {NULL}
};

static PyTypeObject Stamp_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_builtinsub.Stamp",
    .tp_basicsize = sizeof(StampObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    /* CPython's inherited datetime_alloc allocates a bare datetime, ignoring tp_basicsize. */
    .tp_alloc = PyType_GenericAlloc,
    .tp_new = stamp_new,
    .tp_members = stamp_members,
};

/* ---- spec type over datetime with its own `_year` (pandas' Cython _Timestamp) ---- */

typedef struct {
    PyDateTime_DateTime base;
    long long value;
    int year;
} TickObject;

static PyObject *
tick_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    long long value;
    if (!PyArg_ParseTuple(args, "L:Tick", &value)) {
        return NULL;
    }
    int year = 1970 + (int)(value / 1000);
    PyObject *base_args = Py_BuildValue("(iii)", year, 1 + (int)(value % 12), 1);
    if (base_args == NULL) {
        return NULL;
    }
    PyObject *self = PyDateTimeAPI->DateTimeType->tp_new(type, base_args, NULL);
    Py_DECREF(base_args);
    if (self != NULL) {
        ((TickObject *)self)->value = value;
        ((TickObject *)self)->year = year;
    }
    return self;
}

static long tick_deallocs;

/* Cython's shape: the subtype's deallocator ends in its base type's, then releases the
   instance's reference to its heap type. */
static void
tick_dealloc(PyObject *self)
{
    PyTypeObject *type = Py_TYPE(self);
    tick_deallocs++;
    PyDateTimeAPI->DateTimeType->tp_dealloc(self);
    Py_DECREF(type);
}

static PyObject *
tick_get_deallocs(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    return PyLong_FromLong(tick_deallocs);
}

static PyObject *
tick_get_year(PyObject *self, void *closure)
{
    return PyLong_FromLong(((TickObject *)self)->year);
}

static PyObject *
tick_get_value(PyObject *self, void *closure)
{
    return PyLong_FromLongLong(((TickObject *)self)->value);
}

/* Read-only, as Cython's `cdef readonly` attributes: the name is one the base's own storage
   must not depend on. */
static PyGetSetDef tick_getset[] = {
    {"_year", tick_get_year, NULL, NULL, NULL},
    {"_value", tick_get_value, NULL, NULL, NULL},
    {NULL}
};

static PyType_Slot tick_slots[] = {
    {Py_tp_new, tick_new},
    /* CPython's inherited datetime_alloc ignores the basic size. */
    {Py_tp_alloc, PyType_GenericAlloc},
    {Py_tp_getset, tick_getset},
    {Py_tp_dealloc, tick_dealloc},
    {0, NULL}
};

static PyType_Spec tick_spec = {
    .name = "t_builtinsub.Tick",
    .basicsize = sizeof(TickObject),
    .flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .slots = tick_slots,
};

/* ---- weakref.ref subclass whose tp_new calls the base's (gevent's ValuedWeakRef) ---- */

typedef struct {
    PyWeakReference base;
    int tag;
} TaggedRefObject;

static PyObject *
tagged_ref_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    PyObject *self = _PyWeakref_RefType.tp_new(type, args, kwargs);
    if (self != NULL) {
        ((TaggedRefObject *)self)->tag = (int)PyTuple_GET_SIZE(args) * 100 + 7;
    }
    return self;
}

static PyMemberDef tagged_ref_members[] = {
    {"tag", Py_T_INT, offsetof(TaggedRefObject, tag), Py_READONLY, NULL},
    {NULL}
};

static PyTypeObject TaggedRef_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_builtinsub.TaggedRef",
    .tp_basicsize = sizeof(TaggedRefObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_new = tagged_ref_new,
    .tp_members = tagged_ref_members,
};

/* ---- static type over object with its own tp_dealloc (Python subclasses must die) ---- */

typedef struct {
    PyObject_HEAD
    PyObject *payload;
} HolderObject;

static long holder_deallocs;

static void
holder_dealloc(PyObject *self)
{
    holder_deallocs++;
    Py_CLEAR(((HolderObject *)self)->payload);
    Py_TYPE(self)->tp_free(self);
}

static PyObject *
holder_get_deallocs(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    return PyLong_FromLong(holder_deallocs);
}

static PyMemberDef holder_members[] = {
    {"payload", Py_T_OBJECT_EX, offsetof(HolderObject, payload), 0, NULL},
    {NULL}
};

static PyTypeObject Holder_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_builtinsub.Holder",
    .tp_basicsize = sizeof(HolderObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_new = PyType_GenericNew,
    .tp_dealloc = holder_dealloc,
    .tp_members = holder_members,
};

/* ---- GC type whose tp_dealloc type-checks against itself (greenlet's green_dealloc) ---- */

typedef struct {
    PyObject_HEAD
    PyObject *payload;
} CheckedObject;

static PyTypeObject Checked_Type;
static long checked_deallocs;
static long checked_typecheck_failures;
static PyObject *checked_hook;

static int
checked_traverse(PyObject *self, visitproc visit, void *arg)
{
    Py_VISIT(((CheckedObject *)self)->payload);
    return 0;
}

static int
checked_clear(PyObject *self)
{
    Py_CLEAR(((CheckedObject *)self)->payload);
    return 0;
}

static void
checked_dealloc(PyObject *self)
{
    PyObject_GC_UnTrack(self);
    checked_deallocs++;
    /* Python code first (greenlet's green_dealloc kills the greenlet): it may reuse memory the
       collector freed. */
    if (checked_hook != NULL) {
        PyObject *exc = PyErr_GetRaisedException();
        Py_SET_REFCNT(self, 1);
        PyObject *result = PyObject_CallOneArg(checked_hook, self);
        Py_SET_REFCNT(self, 0);
        if (result == NULL) {
            PyErr_WriteUnraisable(checked_hook);
        }
        Py_XDECREF(result);
        PyErr_SetRaisedException(exc);
    }
    if (!PyObject_TypeCheck(self, &Checked_Type)) {
        checked_typecheck_failures++;
    }
    Py_CLEAR(((CheckedObject *)self)->payload);
    Py_TYPE(self)->tp_free(self);
}

static PyObject *
checked_set_hook(PyObject *module, PyObject *hook)
{
    Py_XSETREF(checked_hook, hook == Py_None ? NULL : Py_NewRef(hook));
    Py_RETURN_NONE;
}

static PyObject *
checked_counts(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    return Py_BuildValue("(ll)", checked_deallocs, checked_typecheck_failures);
}

static PyMemberDef checked_members[] = {
    {"payload", Py_T_OBJECT_EX, offsetof(CheckedObject, payload), 0, NULL},
    {NULL}
};

static PyTypeObject Checked_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_builtinsub.Checked",
    .tp_basicsize = sizeof(CheckedObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE | Py_TPFLAGS_HAVE_GC,
    .tp_new = PyType_GenericNew,
    .tp_dealloc = checked_dealloc,
    .tp_traverse = checked_traverse,
    .tp_clear = checked_clear,
    .tp_members = checked_members,
};

/* ---- spec types over object: inherited tp_new (Plain) and their own (Owned) ---- */

typedef struct {
    PyObject_HEAD
    int n;
} PlainObject;

static PyMemberDef plain_members[] = {
    {"n", Py_T_INT, offsetof(PlainObject, n), 0, NULL},
    {NULL}
};

static PyType_Slot plain_slots[] = {
    {Py_tp_members, plain_members},
    {0, NULL}
};

static PyType_Spec plain_spec = {
    .name = "t_builtinsub.Plain",
    .basicsize = sizeof(PlainObject),
    .flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .slots = plain_slots,
};

static PyType_Slot owned_slots[] = {
    {Py_tp_members, plain_members},
    {Py_tp_new, PyType_GenericNew},
    {0, NULL}
};

static PyType_Spec owned_spec = {
    .name = "t_builtinsub.Owned",
    .basicsize = sizeof(PlainObject),
    .flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .slots = owned_slots,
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
    {"tick_deallocs", tick_get_deallocs, METH_NOARGS, NULL},
    {"holder_deallocs", holder_get_deallocs, METH_NOARGS, NULL},
    {"checked_counts", checked_counts, METH_NOARGS, NULL},
    {"checked_set_hook", checked_set_hook, METH_O, NULL},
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
    Failure_Type.tp_base = (PyTypeObject *)PyExc_ValueError;
    Error_Type.tp_base = (PyTypeObject *)PyExc_Exception;
    StaticProperty_Type.tp_base = &PyProperty_Type;
    TaggedRef_Type.tp_base = &_PyWeakref_RefType;
    PyDateTime_IMPORT;
    if (PyDateTimeAPI == NULL) {
        return NULL;
    }
    Stamp_Type.tp_base = PyDateTimeAPI->DateTimeType;
    if (PyType_Ready(&Measure_Type) < 0 || PyType_Ready(&Pair_Type) < 0 ||
        PyType_Ready(&CountingDict_Type) < 0 || PyType_Ready(&Failure_Type) < 0 ||
        PyType_Ready(&Error_Type) < 0 || PyType_Ready(&StaticProperty_Type) < 0 ||
        PyType_Ready(&Stamp_Type) < 0 || PyType_Ready(&TaggedRef_Type) < 0 ||
        PyType_Ready(&Holder_Type) < 0 || PyType_Ready(&Checked_Type) < 0) {
        return NULL;
    }
    PyObject *module = PyModule_Create(&module_def);
    if (module == NULL) {
        return NULL;
    }
    if (PyModule_AddObjectRef(module, "Measure", (PyObject *)&Measure_Type) < 0 ||
        PyModule_AddObjectRef(module, "Pair", (PyObject *)&Pair_Type) < 0 ||
        PyModule_AddObjectRef(module, "CountingDict", (PyObject *)&CountingDict_Type) < 0 ||
        PyModule_AddObjectRef(module, "Failure", (PyObject *)&Failure_Type) < 0 ||
        PyModule_AddObjectRef(module, "Error", (PyObject *)&Error_Type) < 0 ||
        PyModule_AddObjectRef(module, "static_property", (PyObject *)&StaticProperty_Type) < 0 ||
        PyModule_AddObjectRef(module, "Stamp", (PyObject *)&Stamp_Type) < 0 ||
        PyModule_AddObjectRef(module, "TaggedRef", (PyObject *)&TaggedRef_Type) < 0 ||
        PyModule_AddObjectRef(module, "Holder", (PyObject *)&Holder_Type) < 0 ||
        PyModule_AddObjectRef(module, "Checked", (PyObject *)&Checked_Type) < 0 ||
        PyModule_Add(module, "Plain", PyType_FromSpec(&plain_spec)) < 0 ||
        PyModule_Add(module, "Owned", PyType_FromSpec(&owned_spec)) < 0 ||
        PyModule_Add(module, "Tick",
                     PyType_FromSpecWithBases(&tick_spec,
                                              (PyObject *)PyDateTimeAPI->DateTimeType)) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    return module;
}
