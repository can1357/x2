/* The type-object C API (contract area W3): PyType_Ready of static types (base default,
   multiple C bases as numpy's float64(floating, float), flag and slot inheritance, tp_new
   rules), PyType_FromSpec/FromMetaclass/FromModuleAndSpec (negative basicsize, special
   members, immutable types, tokens, slot errors), the builtin statics' fields, the query
   functions (names, flags, slots, subtype tests, lookups, module association) and type
   mirrors of Python classes.  Results are deterministic values, never addresses. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stddef.h>
#include <string.h>

static PyObject *
take_error(void)
{
    PyObject *exc = PyErr_GetRaisedException();
    if (exc == NULL) {
        Py_RETURN_NONE;
    }
    PyObject *r = PyUnicode_FromFormat("%s: %S", Py_TYPE(exc)->tp_name, exc);
    Py_DECREF(exc);
    return r;
}

/* ---- static types -------------------------------------------------------------------- */

typedef struct {
    PyObject_HEAD
    long value;
} BaseObject;

static PyObject *
base_new(PyTypeObject *type, PyObject *args, PyObject *kwds)
{
    long value = 0;
    if (!PyArg_ParseTuple(args, "|l", &value)) {
        return NULL;
    }
    BaseObject *self = (BaseObject *)type->tp_alloc(type, 0);
    if (self != NULL) {
        self->value = value;
    }
    return (PyObject *)self;
}

static PyObject *
base_get_value(PyObject *self, void *closure)
{
    return PyLong_FromLong(((BaseObject *)self)->value);
}

static PyObject *
base_twice(PyObject *self, PyObject *unused)
{
    return PyLong_FromLong(2 * ((BaseObject *)self)->value);
}

static PyObject *
base_repr(PyObject *self)
{
    return PyUnicode_FromFormat("<Base %ld>", ((BaseObject *)self)->value);
}

static PyObject *
base_richcompare(PyObject *a, PyObject *b, int op)
{
    if (!PyObject_TypeCheck(b, Py_TYPE(a)) || (op != Py_EQ && op != Py_NE)) {
        Py_RETURN_NOTIMPLEMENTED;
    }
    int same = ((BaseObject *)a)->value == ((BaseObject *)b)->value;
    return PyBool_FromLong(op == Py_EQ ? same : !same);
}

static PyMethodDef base_methods[] = {
    {"twice", base_twice, METH_NOARGS, "twice()\n--\n\nTwice the value."},
    {NULL},
};

static PyGetSetDef base_getset[] = {
    {"value", base_get_value, NULL, "the value", NULL},
    {NULL},
};

static PyTypeObject BaseType = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w3_types.Base",
    .tp_basicsize = sizeof(BaseObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    .tp_doc = "Base(value=0)\n--\n\nA base type.",
    .tp_new = base_new,
    .tp_repr = base_repr,
    .tp_richcompare = base_richcompare,
    .tp_methods = base_methods,
    .tp_getset = base_getset,
};

/* A subtype adding nothing: inherits tp_new, repr, richcompare (and not hash, since the
   base sets richcompare without hash: __hash__ is None). */
static PyTypeObject DerivedType = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w3_types.Derived",
    .tp_flags = Py_TPFLAGS_DEFAULT,
};

/* No tp_new over object: instantiation is disallowed. */
static PyTypeObject AbstractType = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w3_types.Abstract",
    .tp_basicsize = sizeof(PyObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
};

/* numpy's layout: generic -> floating, and float64(floating, float). */
static PyTypeObject GenericType = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w3_types.generic",
    .tp_basicsize = sizeof(PyObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
};

static PyTypeObject FloatingType = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w3_types.floating",
    .tp_basicsize = sizeof(PyObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
};

static PyTypeObject Float64Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w3_types.float64",
    .tp_basicsize = sizeof(PyFloatObject),
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
};

/* A static type over tuple: the fast-subclass bit is inherited. */
static PyTypeObject PairType = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w3_types.Pair",
    .tp_flags = Py_TPFLAGS_DEFAULT,
};

/* ---- heap types from specs ---------------------------------------------------------- */

typedef struct {
    long payload;
    PyObject *weaklist;
    PyObject *dict;
} HeapData;

static PyMemberDef heap_members[] = {
    {"payload", Py_T_LONG, offsetof(HeapData, payload), Py_RELATIVE_OFFSET, "payload"},
    {"__weaklistoffset__", Py_T_PYSSIZET, offsetof(HeapData, weaklist), Py_READONLY | Py_RELATIVE_OFFSET},
    {"__dictoffset__", Py_T_PYSSIZET, offsetof(HeapData, dict), Py_READONLY | Py_RELATIVE_OFFSET},
    {NULL},
};

static int heap_token;

static int
heap_traverse(PyObject *self, visitproc visit, void *arg)
{
    Py_VISIT(Py_TYPE(self));
    return 0;
}

static PyType_Slot heap_slots[] = {
    {Py_tp_members, heap_members},
    {Py_tp_doc, "Heap(...)\n--\n\nA heap type."},
    {Py_tp_traverse, heap_traverse},
    {Py_tp_token, Py_TP_USE_SPEC},
    {0, NULL},
};

static PyType_Spec heap_spec = {
    .name = "w3_types.sub.Heap",
    .basicsize = -(int)sizeof(HeapData),
    .flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE | Py_TPFLAGS_HAVE_GC,
    .slots = heap_slots,
};

static PyType_Slot frozen_slots[] = {
    {0, NULL},
};

static PyType_Spec frozen_spec = {
    .name = "w3_types.Frozen",
    .basicsize = 0,
    .flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_IMMUTABLETYPE,
    .slots = frozen_slots,
};

static PyType_Spec nomodule_spec = {
    .name = "NoModule",
    .basicsize = 0,
    .flags = Py_TPFLAGS_DEFAULT,
    .slots = frozen_slots,
};

static PyType_Slot bad_slots[] = {
    {Py_tp_doc, "x"},
    {200, NULL},
    {0, NULL},
};

static PyType_Spec bad_spec = {
    .name = "w3_types.Bad",
    .flags = Py_TPFLAGS_DEFAULT,
    .slots = bad_slots,
};

static PyType_Slot dup_slots[] = {
    {Py_tp_members, heap_members},
    {Py_tp_members, heap_members},
    {0, NULL},
};

static PyType_Spec dup_spec = {
    .name = "w3_types.Dup",
    .basicsize = -(int)sizeof(HeapData),
    .flags = Py_TPFLAGS_DEFAULT,
    .slots = dup_slots,
};

static PyType_Spec noname_spec = {
    .name = NULL,
    .flags = Py_TPFLAGS_DEFAULT,
    .slots = frozen_slots,
};

static PyModuleDef w3_module;

/* ---- module functions ---------------------------------------------------------------- */

static PyObject *
type_facts(PyObject *self, PyObject *arg)
{
    if (!PyType_Check(arg)) {
        PyErr_SetString(PyExc_TypeError, "expected a type");
        return NULL;
    }
    PyTypeObject *tp = (PyTypeObject *)arg;
    unsigned long f = PyType_GetFlags(tp);
    return Py_BuildValue(
        "{s:s,s:n,s:n,s:i,s:i,s:i,s:i,s:i,s:i,s:i,s:i,s:i,s:i,s:i,s:i}",
        "tp_name", tp->tp_name,
        "basicsize", tp->tp_basicsize,
        "itemsize", tp->tp_itemsize,
        "heap", !!(f & Py_TPFLAGS_HEAPTYPE),
        "basetype", !!(f & Py_TPFLAGS_BASETYPE),
        "ready", !!(f & Py_TPFLAGS_READY),
        "immutable", !!(f & Py_TPFLAGS_IMMUTABLETYPE),
        "gc", !!(f & Py_TPFLAGS_HAVE_GC),
        "long", !!(f & Py_TPFLAGS_LONG_SUBCLASS),
        "tuple", !!(f & Py_TPFLAGS_TUPLE_SUBCLASS),
        "unicode", !!(f & Py_TPFLAGS_UNICODE_SUBCLASS),
        "type", !!(f & Py_TPFLAGS_TYPE_SUBCLASS),
        "exc", !!(f & Py_TPFLAGS_BASE_EXC_SUBCLASS),
        "disallow", !!(f & Py_TPFLAGS_DISALLOW_INSTANTIATION),
        "sequence", !!(f & Py_TPFLAGS_SEQUENCE));
}

static PyObject *
names(PyObject *self, PyObject *arg)
{
    PyTypeObject *tp = (PyTypeObject *)arg;
    PyObject *name = PyType_GetName(tp);
    PyObject *qualname = PyType_GetQualName(tp);
    PyObject *full = PyType_GetFullyQualifiedName(tp);
    PyObject *module = PyType_GetModuleName(tp);
    PyObject *error = take_error();
    PyObject *r = Py_BuildValue("(OOOOsO)", name ? name : Py_None, qualname ? qualname : Py_None,
                                full ? full : Py_None, module ? module : Py_None,
                                _PyType_Name(tp), error);
    Py_XDECREF(name);
    Py_XDECREF(qualname);
    Py_XDECREF(full);
    Py_XDECREF(module);
    Py_XDECREF(error);
    return r;
}

static PyObject *
is_subtype(PyObject *self, PyObject *args)
{
    PyObject *a, *b;
    if (!PyArg_ParseTuple(args, "OO", &a, &b)) {
        return NULL;
    }
    return PyBool_FromLong(PyType_IsSubtype((PyTypeObject *)a, (PyTypeObject *)b));
}

static PyObject *
builtin_statics(PyObject *self, PyObject *unused)
{
    /* Builtin statics are the types of builtin objects, with CPython's sizes. */
    PyObject *one = PyLong_FromLong(1);
    PyObject *text = PyUnicode_FromString("x");
    PyObject *list = PyList_New(0);
    PyObject *r = Py_BuildValue(
        "(iiiinnnnnn)",
        Py_TYPE(one) == &PyLong_Type,
        Py_TYPE(text) == &PyUnicode_Type,
        Py_TYPE(list) == &PyList_Type,
        Py_TYPE(&PyLong_Type) == &PyType_Type,
        PyLong_Type.tp_basicsize, PyFloat_Type.tp_basicsize, PyTuple_Type.tp_itemsize,
        PyBaseObject_Type.tp_basicsize, PyType_Type.tp_basicsize, PyBytes_Type.tp_basicsize);
    Py_DECREF(one);
    Py_DECREF(text);
    Py_DECREF(list);
    return r;
}

static PyObject *
base_chain(PyObject *self, PyObject *arg)
{
    PyTypeObject *tp = (PyTypeObject *)arg;
    PyObject *r = PyList_New(0);
    for (; tp != NULL; tp = tp->tp_base) {
        PyObject *s = PyUnicode_FromString(tp->tp_name);
        PyList_Append(r, s);
        Py_DECREF(s);
    }
    return r;
}

static PyObject *
lookup(PyObject *self, PyObject *args)
{
    PyObject *type, *name;
    if (!PyArg_ParseTuple(args, "OU", &type, &name)) {
        return NULL;
    }
    PyObject *found = _PyType_Lookup((PyTypeObject *)type, name);
    if (found == NULL) {
        Py_RETURN_NONE;
    }
    return PyUnicode_FromString(Py_TYPE(found)->tp_name);
}

static PyObject *
get_slots(PyObject *self, PyObject *arg)
{
    PyTypeObject *tp = (PyTypeObject *)arg;
    PyObject *r = Py_BuildValue(
        "(iiiii)",
        PyType_GetSlot(tp, Py_tp_repr) == (void *)base_repr,
        PyType_GetSlot(tp, Py_tp_new) == (void *)base_new,
        PyType_GetSlot(tp, Py_tp_richcompare) == (void *)base_richcompare,
        PyType_GetSlot(tp, Py_nb_add) == NULL,
        PyType_GetSlot(tp, Py_tp_hash) == (void *)PyObject_HashNotImplemented);
    return r;
}

static PyObject *
get_slot_id(PyObject *self, PyObject *args)
{
    PyObject *type;
    int id;
    if (!PyArg_ParseTuple(args, "Oi", &type, &id)) {
        return NULL;
    }
    void *p = PyType_GetSlot((PyTypeObject *)type, id);
    if (PyErr_Occurred()) {
        return take_error();
    }
    return PyBool_FromLong(p != NULL);
}

static PyObject *
make_heap(PyObject *self, PyObject *bases)
{
    PyObject *t = PyType_FromModuleAndSpec(self, &heap_spec, bases == Py_None ? NULL : bases);
    if (t == NULL) {
        return NULL;
    }
    PyTypeObject *tp = (PyTypeObject *)t;
    PyObject *dict = PyType_GetDict(tp);
    int has_weak = PyDict_GetItemString(dict, "__weaklistoffset__") != NULL;
    int has_dictoff = PyDict_GetItemString(dict, "__dictoffset__") != NULL;
    int has_payload = PyDict_GetItemString(dict, "payload") != NULL;
    Py_DECREF(dict);
    PyTypeObject *found = NULL;
    int by_token = PyType_GetBaseByToken(tp, &heap_spec, &found);
    int same = found == tp;
    Py_XDECREF(found);
    PyObject *module = PyType_GetModule(tp);
    PyObject *by_def = PyType_GetModuleByDef(tp, &w3_module);
    PyObject *r = Py_BuildValue(
        "(Oniiiiiiinii)", t, PyType_GetTypeDataSize(tp),
        tp->tp_weaklistoffset > 0, tp->tp_dictoffset > 0,
        has_weak, has_dictoff, has_payload, by_token, same,
        tp->tp_basicsize - PyBaseObject_Type.tp_basicsize,
        module == self, by_def == self);
    Py_DECREF(t);
    return r;
}

static PyObject *
heap_payload_roundtrip(PyObject *self, PyObject *type)
{
    PyObject *obj = PyObject_CallNoArgs(type);
    if (obj == NULL) {
        return NULL;
    }
    HeapData *data = PyObject_GetTypeData(obj, (PyTypeObject *)type);
    data->payload = 41;
    PyObject *payload = PyObject_GetAttrString(obj, "payload");
    PyObject *r = Py_BuildValue("(NO)", payload, Py_TYPE(obj) == (PyTypeObject *)type ? Py_True : Py_False);
    Py_DECREF(obj);
    return r;
}

static PyObject *
spec_error(PyObject *self, PyObject *arg)
{
    long which = PyLong_AsLong(arg);
    PyType_Spec *spec = which == 0 ? &bad_spec : which == 1 ? &dup_spec : &noname_spec;
    PyObject *t = PyType_FromSpec(spec);
    if (t != NULL) {
        Py_DECREF(t);
        Py_RETURN_NONE;
    }
    return take_error();
}

static PyObject *
make_frozen(PyObject *self, PyObject *unused)
{
    return PyType_FromSpec(&frozen_spec);
}

static PyObject *
immutable_from_mutable(PyObject *self, PyObject *base)
{
    PyObject *t = PyType_FromSpecWithBases(&frozen_spec, base);
    if (t != NULL) {
        Py_DECREF(t);
        Py_RETURN_NONE;
    }
    return take_error();
}

static PyObject *
no_module(PyObject *self, PyObject *unused)
{
    PyObject *t = PyType_FromSpec(&nomodule_spec);
    if (t == NULL) {
        return take_error();
    }
    PyObject *module = PyType_GetModule((PyTypeObject *)t);
    PyObject *error = take_error();
    PyObject *by_def = PyType_GetModuleByDef((PyTypeObject *)t, &w3_module);
    PyObject *error2 = take_error();
    PyObject *r = Py_BuildValue("(ONN)", t, error, error2);
    (void)module;
    (void)by_def;
    Py_DECREF(t);
    return r;
}

static PyObject *
freeze(PyObject *self, PyObject *type)
{
    if (PyType_Freeze((PyTypeObject *)type) < 0) {
        return take_error();
    }
    return PyBool_FromLong(PyType_HasFeature((PyTypeObject *)type, Py_TPFLAGS_IMMUTABLETYPE));
}

static PyObject *
base_by_token_error(PyObject *self, PyObject *arg)
{
    PyTypeObject *found = NULL;
    int r1 = PyType_GetBaseByToken((PyTypeObject *)arg, NULL, &found);
    PyObject *e1 = take_error();
    int r2 = PyType_GetBaseByToken(&PyLong_Type, &heap_token, &found);
    return Py_BuildValue("(iNiO)", r1, e1, r2, found == NULL ? Py_True : Py_False);
}

static PyObject *
mirror_facts(PyObject *self, PyObject *arg)
{
    /* A Python class crossing into C gets a heap type mirror. */
    PyTypeObject *tp = (PyTypeObject *)arg;
    unsigned long f = tp->tp_flags;
    return Py_BuildValue(
        "(siiiisn)",
        tp->tp_name, !!(f & Py_TPFLAGS_HEAPTYPE), !!(f & Py_TPFLAGS_HAVE_GC),
        !!(f & Py_TPFLAGS_MANAGED_DICT), PyType_IsSubtype(tp, &BaseType),
        tp->tp_base ? tp->tp_base->tp_name : "-", tp->tp_basicsize);
}

/* tp_new assigned after PyType_Ready (numpy's string DTypes): calls reach the new function,
   with (Late) or without (LateInherit, then PyType_Modified) a __new__ of their own. */
static PyTypeObject LateType = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w3_types.Late",
    .tp_flags = Py_TPFLAGS_DEFAULT,
    .tp_new = base_new,
};

static PyTypeObject LateInheritType = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "w3_types.LateInherit",
    .tp_flags = Py_TPFLAGS_DEFAULT,
};

static PyObject *
late_new(PyTypeObject *type, PyObject *args, PyObject *kwds)
{
    BaseObject *self = (BaseObject *)type->tp_alloc(type, 0);
    if (self != NULL) {
        self->value = 100 + PyTuple_GET_SIZE(args);
    }
    return (PyObject *)self;
}

static PyObject *
derived_hash(PyObject *self, PyObject *unused)
{
    return PyBool_FromLong(DerivedType.tp_hash == PyObject_HashNotImplemented);
}

static PyMethodDef module_methods[] = {
    {"type_facts", type_facts, METH_O},
    {"names", names, METH_O},
    {"is_subtype", is_subtype, METH_VARARGS},
    {"builtin_statics", builtin_statics, METH_NOARGS},
    {"base_chain", base_chain, METH_O},
    {"lookup", lookup, METH_VARARGS},
    {"get_slots", get_slots, METH_O},
    {"get_slot_id", get_slot_id, METH_VARARGS},
    {"make_heap", make_heap, METH_O},
    {"heap_payload_roundtrip", heap_payload_roundtrip, METH_O},
    {"spec_error", spec_error, METH_O},
    {"make_frozen", make_frozen, METH_NOARGS},
    {"immutable_from_mutable", immutable_from_mutable, METH_O},
    {"no_module", no_module, METH_NOARGS},
    {"freeze", freeze, METH_O},
    {"base_by_token_error", base_by_token_error, METH_O},
    {"mirror_facts", mirror_facts, METH_O},
    {"derived_hash", derived_hash, METH_NOARGS},
    {NULL},
};

static PyModuleDef w3_module = {
    PyModuleDef_HEAD_INIT,
    .m_name = "w3_types",
    .m_methods = module_methods,
};

PyMODINIT_FUNC
PyInit_w3_types(void)
{
    DerivedType.tp_base = &BaseType;
    FloatingType.tp_base = &GenericType;
    Float64Type.tp_base = &FloatingType;
    PairType.tp_base = &PyTuple_Type;
    LateType.tp_base = &BaseType;
    LateInheritType.tp_base = &BaseType;
    if (PyType_Ready(&BaseType) < 0 || PyType_Ready(&DerivedType) < 0
        || PyType_Ready(&AbstractType) < 0 || PyType_Ready(&GenericType) < 0
        || PyType_Ready(&FloatingType) < 0 || PyType_Ready(&PairType) < 0) {
        return NULL;
    }
    if (PyType_Ready(&LateType) < 0 || PyType_Ready(&LateInheritType) < 0) {
        return NULL;
    }
    LateType.tp_new = late_new;
    LateInheritType.tp_new = late_new;
    PyType_Modified(&LateInheritType);
    Float64Type.tp_bases = PyTuple_Pack(2, &FloatingType, &PyFloat_Type);
    if (Float64Type.tp_bases == NULL || PyType_Ready(&Float64Type) < 0) {
        return NULL;
    }
    PyObject *m = PyModule_Create(&w3_module);
    if (m == NULL) {
        return NULL;
    }
    if (PyModule_AddType(m, &BaseType) < 0 || PyModule_AddType(m, &DerivedType) < 0
        || PyModule_AddType(m, &AbstractType) < 0 || PyModule_AddType(m, &GenericType) < 0
        || PyModule_AddType(m, &FloatingType) < 0 || PyModule_AddType(m, &Float64Type) < 0
        || PyModule_AddType(m, &PairType) < 0 || PyModule_AddType(m, &LateType) < 0
        || PyModule_AddType(m, &LateInheritType) < 0) {
        Py_DECREF(m);
        return NULL;
    }
    return m;
}
