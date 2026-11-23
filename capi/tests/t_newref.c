/* _Py_NewReference on a free-listed block (asyncpg's Record): the deallocator keeps the block
   and its type reference instead of calling tp_free, and the constructor revives it with
   _Py_NewReference (count 1), refills it and tracks it again.  The revived object must
   deallocate again at its next death, from C (Py_DECREF) and from Python (collection). */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stddef.h>

typedef struct {
    PyObject_HEAD
    PyObject *payload;
    long serial;
} RecObject;

static PyTypeObject *Rec_Type;
static PyTypeObject *Plain_Type;
static RecObject *free_slot;
static long deallocs, reuses, serials;

static int
rec_traverse(PyObject *self, visitproc visit, void *arg)
{
    Py_VISIT(Py_TYPE(self));
    Py_VISIT(((RecObject *)self)->payload);
    return 0;
}

static int
rec_clear(PyObject *self)
{
    Py_CLEAR(((RecObject *)self)->payload);
    return 0;
}

static void
rec_dealloc(PyObject *self)
{
    PyTypeObject *tp = Py_TYPE(self);
    PyObject_GC_UnTrack(self);
    rec_clear(self);
    deallocs++;
    if (free_slot == NULL) {
        /* Keep the block and the type reference, as CPython's own free lists do. */
        free_slot = (RecObject *)self;
        return;
    }
    tp->tp_free(self);
    Py_DECREF(tp);
}

static PyObject *
rec_make(PyObject *payload)
{
    RecObject *o;
    if (free_slot != NULL) {
        o = free_slot;
        free_slot = NULL;
        _Py_NewReference((PyObject *)o);
        reuses++;
    }
    else {
        o = PyObject_GC_New(RecObject, Rec_Type);
        if (o == NULL) {
            return NULL;
        }
    }
    o->payload = Py_NewRef(payload);
    o->serial = ++serials;
    PyObject_GC_Track(o);
    return (PyObject *)o;
}

static PyObject *
make(PyObject *module, PyObject *payload)
{
    return rec_make(payload);
}

static PyObject *
stats(PyObject *module, PyObject *unused)
{
    return Py_BuildValue("{sl,sl,sO}", "deallocs", deallocs, "reuses", reuses,
                         "free", free_slot != NULL ? Py_True : Py_False);
}

static PyObject *
tracked(PyObject *module, PyObject *o)
{
    return PyBool_FromLong(PyObject_GC_IsTracked(o));
}

/* cycle(n): n objects made and released in C only; each must see count 1 when made. */
static PyObject *
cycle(PyObject *module, PyObject *arg)
{
    long n = PyLong_AsLong(arg);
    if (n == -1 && PyErr_Occurred()) {
        return NULL;
    }
    for (long i = 0; i < n; i++) {
        PyObject *o = rec_make(arg);
        if (o == NULL) {
            return NULL;
        }
        if (Py_REFCNT(o) != 1) {
            Py_DECREF(o);
            return PyErr_Format(PyExc_AssertionError, "count %zd after make", Py_REFCNT(o));
        }
        Py_DECREF(o);
    }
    return stats(module, NULL);
}

/* raw(): a PyObject_Malloc block of the non-GC Plain type, given its type by hand and counted
   by _Py_NewReferenceNoTotal (CPython's own PyObject_Init order); the caller takes the type
   reference. */
static PyObject *
raw(PyObject *module, PyObject *payload)
{
    RecObject *o = (RecObject *)PyObject_Malloc(sizeof(RecObject));
    if (o == NULL) {
        return PyErr_NoMemory();
    }
    Py_SET_TYPE(o, (PyTypeObject *)Py_NewRef(Plain_Type));
    _Py_NewReferenceNoTotal((PyObject *)o);
    o->payload = Py_NewRef(payload);
    o->serial = -1;
    return (PyObject *)o;
}

static PyMemberDef rec_members[] = {
    {"payload", Py_T_OBJECT_EX, offsetof(RecObject, payload), Py_READONLY, NULL},
    {"serial", Py_T_LONG, offsetof(RecObject, serial), Py_READONLY, NULL},
    {NULL},
};

static PyType_Slot rec_slots[] = {
    {Py_tp_dealloc, rec_dealloc},
    {Py_tp_traverse, rec_traverse},
    {Py_tp_clear, rec_clear},
    {Py_tp_members, rec_members},
    {0, NULL},
};

static PyType_Spec rec_spec = {
    "t_newref.Rec", sizeof(RecObject), 0,
    Py_TPFLAGS_DEFAULT | Py_TPFLAGS_HAVE_GC | Py_TPFLAGS_DISALLOW_INSTANTIATION, rec_slots,
};

static void
plain_dealloc(PyObject *self)
{
    PyTypeObject *tp = Py_TYPE(self);
    rec_clear(self);
    deallocs++;
    tp->tp_free(self);
    Py_DECREF(tp);
}

static PyType_Slot plain_slots[] = {
    {Py_tp_dealloc, plain_dealloc},
    {Py_tp_members, rec_members},
    {0, NULL},
};

static PyType_Spec plain_spec = {
    "t_newref.Plain", sizeof(RecObject), 0,
    Py_TPFLAGS_DEFAULT | Py_TPFLAGS_DISALLOW_INSTANTIATION, plain_slots,
};

static PyMethodDef methods[] = {
    {"make", make, METH_O, NULL},
    {"stats", stats, METH_NOARGS, NULL},
    {"cycle", cycle, METH_O, NULL},
    {"tracked", tracked, METH_O, NULL},
    {"raw", raw, METH_O, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef moduledef = {
    PyModuleDef_HEAD_INIT, "t_newref", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_t_newref(void)
{
    PyObject *module = PyModule_Create(&moduledef);
    if (module == NULL) {
        return NULL;
    }
    Rec_Type = (PyTypeObject *)PyType_FromSpec(&rec_spec);
    if (Rec_Type == NULL || PyModule_AddObjectRef(module, "Rec", (PyObject *)Rec_Type) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    Plain_Type = (PyTypeObject *)PyType_FromSpec(&plain_spec);
    if (Plain_Type == NULL) {
        Py_DECREF(module);
        return NULL;
    }
    return module;
}
