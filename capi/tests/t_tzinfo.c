/* tzinfo subclasses defined in C, as Modules/_zoneinfo.c defines ZoneInfo: a heap type from
   PyType_FromModuleAndSpec whose base is PyDateTimeAPI->TZInfoType and whose instances carry
   C fields after PyDateTime_TZInfo, plus a static type whose tp_base is set to the capsule's
   TZInfoType before PyType_Ready.  fromutc writes `fold` into the fresh result of an
   addition, as _zoneinfo's zoneinfo_fromutc does. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <datetime.h>
#include <stddef.h>

typedef struct {
    PyDateTime_TZInfo base;
    PyObject *offset; /* timedelta */
    PyObject *name;   /* str */
    long calls;
    PyObject *weakreflist;
} FixedObject;

static PyObject *
fixed_new(PyTypeObject *type, PyObject *args, PyObject *kwargs)
{
    int minutes;
    PyObject *name;
    static char *kwlist[] = {"minutes", "name", NULL};
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "iU:Fixed", kwlist, &minutes, &name)) {
        return NULL;
    }
    PyObject *offset = PyDelta_FromDSU(0, minutes * 60, 0);
    if (offset == NULL) {
        return NULL;
    }
    FixedObject *self = (FixedObject *)type->tp_alloc(type, 0);
    if (self == NULL) {
        Py_DECREF(offset);
        return NULL;
    }
    self->offset = offset;
    self->name = Py_NewRef(name);
    self->calls = 0;
    self->weakreflist = NULL;
    return (PyObject *)self;
}

static int
fixed_traverse(PyObject *op, visitproc visit, void *arg)
{
    FixedObject *self = (FixedObject *)op;
    Py_VISIT(Py_TYPE(op));
    Py_VISIT(self->offset);
    Py_VISIT(self->name);
    return 0;
}

static int
fixed_clear(PyObject *op)
{
    FixedObject *self = (FixedObject *)op;
    Py_CLEAR(self->offset);
    Py_CLEAR(self->name);
    return 0;
}

static void
fixed_dealloc(PyObject *op)
{
    PyTypeObject *tp = Py_TYPE(op);
    PyObject_GC_UnTrack(op);
    if (((FixedObject *)op)->weakreflist != NULL) {
        PyObject_ClearWeakRefs(op);
    }
    (void)fixed_clear(op);
    tp->tp_free(op);
    if (tp->tp_flags & Py_TPFLAGS_HEAPTYPE) {
        Py_DECREF(tp);
    }
}

static int
check_dt(PyObject *dt, int allow_none)
{
    if ((allow_none && dt == Py_None) || PyDateTime_Check(dt)) {
        return 0;
    }
    PyErr_Format(PyExc_TypeError, "expected a datetime, got %.200s", Py_TYPE(dt)->tp_name);
    return -1;
}

static PyObject *
fixed_utcoffset(PyObject *op, PyObject *dt)
{
    if (check_dt(dt, 1) < 0) {
        return NULL;
    }
    ((FixedObject *)op)->calls++;
    return Py_NewRef(((FixedObject *)op)->offset);
}

static PyObject *
fixed_dst(PyObject *op, PyObject *dt)
{
    if (check_dt(dt, 1) < 0) {
        return NULL;
    }
    return PyDelta_FromDSU(0, 0, 0);
}

static PyObject *
fixed_tzname(PyObject *op, PyObject *dt)
{
    if (check_dt(dt, 1) < 0) {
        return NULL;
    }
    return Py_NewRef(((FixedObject *)op)->name);
}

/* dt + offset; a zone named "fold" marks the result's fold, in place on an exact datetime
   (the C object was just created) and through replace(fold=1) on a subclass. */
static PyObject *
fixed_fromutc(PyObject *op, PyObject *dt)
{
    if (check_dt(dt, 0) < 0) {
        return NULL;
    }
    if (PyDateTime_DATE_GET_TZINFO(dt) != op) {
        PyErr_SetString(PyExc_ValueError, "fromutc: dt.tzinfo is not self");
        return NULL;
    }
    FixedObject *self = (FixedObject *)op;
    PyObject *result = PyNumber_Add(dt, self->offset);
    if (result == NULL || PyUnicode_CompareWithASCIIString(self->name, "fold") != 0) {
        return result;
    }
    if (PyDateTime_CheckExact(result)) {
        ((PyDateTime_DateTime *)result)->fold = 1;
        return result;
    }
    PyObject *replace = PyObject_GetAttrString(result, "replace");
    Py_DECREF(result);
    if (replace == NULL) {
        return NULL;
    }
    PyObject *args = PyTuple_New(0);
    PyObject *kwargs = Py_BuildValue("{si}", "fold", 1);
    PyObject *folded = NULL;
    if (args != NULL && kwargs != NULL) {
        folded = PyObject_Call(replace, args, kwargs);
    }
    Py_XDECREF(args);
    Py_XDECREF(kwargs);
    Py_DECREF(replace);
    return folded;
}

/* The C fields, read straight from the struct. */
static PyObject *
fixed_state(PyObject *op, PyObject *Py_UNUSED(ignored))
{
    FixedObject *self = (FixedObject *)op;
    return Py_BuildValue("(iOl)", PyDateTime_DELTA_GET_SECONDS(self->offset), self->name,
                         self->calls);
}

static PyMethodDef fixed_methods[] = {
    {"utcoffset", fixed_utcoffset, METH_O, NULL},
    {"dst", fixed_dst, METH_O, NULL},
    {"tzname", fixed_tzname, METH_O, NULL},
    {"fromutc", fixed_fromutc, METH_O, NULL},
    {"state", fixed_state, METH_NOARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static PyMemberDef fixed_members[] = {
    {"calls", Py_T_LONG, offsetof(FixedObject, calls), Py_READONLY, NULL},
    {"__weaklistoffset__", Py_T_PYSSIZET, offsetof(FixedObject, weakreflist), Py_READONLY, NULL},
    {NULL},
};

static PyType_Slot fixed_slots[] = {
    {Py_tp_new, fixed_new},
    {Py_tp_dealloc, fixed_dealloc},
    {Py_tp_traverse, fixed_traverse},
    {Py_tp_clear, fixed_clear},
    {Py_tp_methods, fixed_methods},
    {Py_tp_members, fixed_members},
    {0, NULL},
};

static PyType_Spec fixed_spec = {
    .name = "t_tzinfo.Fixed",
    .basicsize = sizeof(FixedObject),
    .flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE | Py_TPFLAGS_HAVE_GC,
    .slots = fixed_slots,
};

/* A static subclass of tzinfo: always UTC+2, named "Static". */
static PyObject *
static_utcoffset(PyObject *op, PyObject *dt)
{
    return PyDelta_FromDSU(0, 7200, 0);
}

static PyObject *
static_tzname(PyObject *op, PyObject *dt)
{
    return PyUnicode_FromString("Static");
}

static PyMethodDef static_methods[] = {
    {"utcoffset", static_utcoffset, METH_O, NULL},
    {"tzname", static_tzname, METH_O, NULL},
    {NULL, NULL, 0, NULL},
};

static PyTypeObject StaticType = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_tzinfo.Static",
    .tp_basicsize = sizeof(PyDateTime_TZInfo),
    .tp_flags = Py_TPFLAGS_DEFAULT,
    .tp_methods = static_methods,
    .tp_new = PyType_GenericNew,
};

/* The PyTZInfo_Check family and the struct of a datetime whose tzinfo is `obj`. */
static PyObject *
probe(PyObject *module, PyObject *obj)
{
    PyObject *tz = Py_None;
    if (PyDateTime_Check(obj) && PyDateTime_DATE_GET_TZINFO(obj) != Py_None) {
        tz = PyDateTime_DATE_GET_TZINFO(obj);
    }
    return Py_BuildValue("(iiiO)", PyTZInfo_Check(obj), PyTZInfo_CheckExact(obj),
                         PyDateTime_Check(obj) ? PyDateTime_DATE_GET_FOLD(obj) : -1,
                         tz == Py_None ? Py_None : (PyObject *)Py_TYPE(tz));
}

/* A datetime built from C with tzinfo `tz` and the given fold. */
static PyObject *
build(PyObject *module, PyObject *args)
{
    PyObject *tz;
    int fold;
    if (!PyArg_ParseTuple(args, "Oi", &tz, &fold)) {
        return NULL;
    }
    return PyDateTimeAPI->DateTime_FromDateAndTimeAndFold(2024, 3, 31, 1, 30, 0, 0, tz, fold,
                                                          PyDateTimeAPI->DateTimeType);
}

static PyMethodDef module_methods[] = {
    {"probe", probe, METH_O, NULL},
    {"build", build, METH_VARARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static int
module_exec(PyObject *module)
{
    PyDateTime_IMPORT;
    if (PyDateTimeAPI == NULL) {
        return -1;
    }
    PyObject *base = (PyObject *)PyDateTimeAPI->TZInfoType;
    PyObject *fixed = PyType_FromModuleAndSpec(module, &fixed_spec, base);
    if (fixed == NULL) {
        return -1;
    }
    if (PyModule_Add(module, "Fixed", fixed) < 0) {
        return -1;
    }
    StaticType.tp_base = PyDateTimeAPI->TZInfoType;
    if (PyType_Ready(&StaticType) < 0) {
        return -1;
    }
    return PyModule_AddObjectRef(module, "Static", (PyObject *)&StaticType);
}

static PyModuleDef_Slot module_slots[] = {
    {Py_mod_exec, module_exec},
    {0, NULL},
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "t_tzinfo", NULL, 0, module_methods, module_slots, NULL, NULL, NULL,
};

PyMODINIT_FUNC
PyInit_t_tzinfo(void)
{
    return PyModuleDef_Init(&module);
}
