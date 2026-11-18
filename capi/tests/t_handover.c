/* Objects C hands to Python as new references while C keeps them (or parts of them): the
 * idioms whose borrowed or counted pointers must stay valid after the hand-over (ADR 0119). */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static PyObject *held;      /* an object C holds a reference to */
static PyObject *cache;     /* a module-level cached tuple */
static PyTypeObject *Pair;  /* a struct sequence type */

/* A fresh tuple of fresh ints: nothing in C keeps it. */
static PyObject *
fresh(PyObject *self, PyObject *arg)
{
    long base = PyLong_AsLong(arg);
    if (base == -1 && PyErr_Occurred()) {
        return NULL;
    }
    return Py_BuildValue("(ll)", base * 1000, base * 1000 + 1);
}

/* A tuple holding an object C still references: PyTuple_SET_ITEM and Py_BuildValue("O"). */
static PyObject *
with_held(PyObject *self, PyObject *unused)
{
    PyObject *tuple = PyTuple_New(2);
    if (tuple == NULL) {
        return NULL;
    }
    PyTuple_SET_ITEM(tuple, 0, Py_NewRef(held));
    PyObject *built = Py_BuildValue("(O)", held);
    if (built == NULL) {
        Py_DECREF(tuple);
        return NULL;
    }
    PyTuple_SET_ITEM(tuple, 1, built);
    return tuple;
}

/* The object C holds, compared by identity with what Python passes back. */
static PyObject *
held_is(PyObject *self, PyObject *arg)
{
    return PyBool_FromLong(arg == held);
}

/* The object C keeps while handing it out. */
static PyObject *
get_held(PyObject *self, PyObject *unused)
{
    return Py_NewRef(held);
}

/* The module-level cached tuple, returned with a new reference; identity checked later. */
static PyObject *
cached(PyObject *self, PyObject *unused)
{
    return Py_NewRef(cache);
}

static PyObject *
cached_is(PyObject *self, PyObject *arg)
{
    return PyBool_FromLong(arg == cache && Py_REFCNT(cache) >= 2);
}

/* A struct sequence result. */
static PyObject *
pair(PyObject *self, PyObject *arg)
{
    long base = PyLong_AsLong(arg);
    if (base == -1 && PyErr_Occurred()) {
        return NULL;
    }
    PyObject *result = PyStructSequence_New(Pair);
    if (result == NULL) {
        return NULL;
    }
    PyStructSequence_SetItem(result, 0, PyLong_FromLong(base * 2000));
    PyStructSequence_SetItem(result, 1, PyFloat_FromDouble(base + 0.5));
    return result;
}

/* An iterator that reuses its result tuple when only it holds it (CPython's zip trick). */
typedef struct {
    PyObject_HEAD
    long next;
    long stop;
    PyObject *result;
    long reused;
} Counter;

static PyObject *
counter_next(PyObject *op)
{
    Counter *it = (Counter *)op;
    if (it->next >= it->stop) {
        return NULL;
    }
    long value = it->next++;
    PyObject *first = PyLong_FromLong(value * 1000);
    PyObject *second = PyLong_FromLong(value * 1000 + 7);
    if (first == NULL || second == NULL) {
        Py_XDECREF(first);
        Py_XDECREF(second);
        return NULL;
    }
    PyObject *result = it->result;
    if (Py_REFCNT(result) == 1) {
        it->reused++;
        Py_INCREF(result);
        PyObject *old0 = PyTuple_GET_ITEM(result, 0);
        PyObject *old1 = PyTuple_GET_ITEM(result, 1);
        PyTuple_SET_ITEM(result, 0, first);
        PyTuple_SET_ITEM(result, 1, second);
        Py_DECREF(old0);
        Py_DECREF(old1);
        return result;
    }
    result = PyTuple_New(2);
    if (result == NULL) {
        Py_DECREF(first);
        Py_DECREF(second);
        return NULL;
    }
    PyTuple_SET_ITEM(result, 0, first);
    PyTuple_SET_ITEM(result, 1, second);
    return result;
}

static int
counter_traverse(PyObject *op, visitproc visit, void *arg)
{
    Py_VISIT(((Counter *)op)->result);
    Py_VISIT(Py_TYPE(op));
    return 0;
}

static void
counter_dealloc(PyObject *op)
{
    PyTypeObject *tp = Py_TYPE(op);
    PyObject_GC_UnTrack(op);
    Py_CLEAR(((Counter *)op)->result);
    tp->tp_free(op);
    Py_DECREF(tp);
}

static PyObject *
counter_reused(PyObject *op, PyObject *unused)
{
    return PyLong_FromLong(((Counter *)op)->reused);
}

static PyMethodDef counter_methods[] = {
    {"reused", counter_reused, METH_NOARGS, NULL},
    {NULL},
};

static PyType_Slot counter_slots[] = {
    {Py_tp_iter, PyObject_SelfIter},
    {Py_tp_iternext, counter_next},
    {Py_tp_traverse, counter_traverse},
    {Py_tp_dealloc, counter_dealloc},
    {Py_tp_methods, counter_methods},
    {0, NULL},
};

static PyType_Spec counter_spec = {
    "t_handover.Counter", sizeof(Counter), 0, Py_TPFLAGS_DEFAULT | Py_TPFLAGS_HAVE_GC,
    counter_slots,
};

static PyTypeObject *Counter_Type;

static PyObject *
counter(PyObject *self, PyObject *arg)
{
    long stop = PyLong_AsLong(arg);
    if (stop == -1 && PyErr_Occurred()) {
        return NULL;
    }
    Counter *it = PyObject_GC_New(Counter, Counter_Type);
    if (it == NULL) {
        return NULL;
    }
    it->next = 0;
    it->stop = stop;
    it->reused = 0;
    it->result = Py_BuildValue("(OO)", Py_None, Py_None);
    if (it->result == NULL) {
        Py_DECREF(it);
        return NULL;
    }
    PyObject_GC_Track(it);
    return (PyObject *)it;
}

/* A keyword argument parsed as a borrowed "O" and used after more parsing (_decimal's
 * Context(Emin=-9)). */
static PyObject *
keyword(PyObject *self, PyObject *args, PyObject *kwargs)
{
    static char *kwlist[] = {"low", "high", NULL};
    PyObject *low = Py_None, *high = Py_None;
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "|OO", kwlist, &low, &high)) {
        return NULL;
    }
    long total = 0;
    if (low != Py_None) {
        total += PyLong_AsLong(low);
    }
    if (high != Py_None) {
        total += PyLong_AsLong(high);
    }
    if (PyErr_Occurred()) {
        return NULL;
    }
    return PyLong_FromLong(total);
}

/* Ints and floats made in a C loop and dropped at once; every 100th goes into a list first
 * and is read after its own reference is gone (the list keeps it), and one goes into a tuple
 * read back through PyTuple_GET_ITEM. */
static PyObject *
numbers(PyObject *self, PyObject *arg)
{
    long n = PyLong_AsLong(arg);
    if (n == -1 && PyErr_Occurred()) {
        return NULL;
    }
    PyObject *list = PyList_New(0);
    if (list == NULL) {
        return NULL;
    }
    double total = 0;
    for (long i = 0; i < n; i++) {
        PyObject *v = (i & 1) ? PyFloat_FromDouble(i + 0.25) : PyLong_FromLong(100000 + i);
        if (v == NULL) {
            Py_DECREF(list);
            return NULL;
        }
        int keep = i % 100 == 0;
        if (keep) {
            if (PyList_Append(list, v) < 0) {
                Py_DECREF(v);
                Py_DECREF(list);
                return NULL;
            }
            Py_DECREF(v); /* the list keeps it */
        }
        total += PyFloat_AsDouble(v);
        if (!keep) {
            Py_DECREF(v);
        }
    }
    PyObject *result = PyTuple_New(3);
    if (result == NULL) {
        Py_DECREF(list);
        return NULL;
    }
    PyTuple_SET_ITEM(result, 0, list);
    PyTuple_SET_ITEM(result, 1, PyFloat_FromDouble(total));
    PyTuple_SET_ITEM(result, 2, PyLong_FromLong(n * 7));
    long check = PyLong_AsLong(PyTuple_GET_ITEM(result, 2));
    if (check != n * 7) {
        Py_DECREF(result);
        PyErr_SetString(PyExc_AssertionError, "tuple item changed");
        return NULL;
    }
    return result;
}

/* An instance whose attribute lookup runs through a C tp_getattro: every `p.hit` is a fresh
 * bound method made by PyObject_GenericGetAttr. */
typedef struct {
    PyObject_HEAD
    long hits;
} Probe;

static PyObject *
probe_hit(PyObject *op, PyObject *unused)
{
    ((Probe *)op)->hits++;
    return PyLong_FromLong(((Probe *)op)->hits);
}

static PyObject *
probe_getattro(PyObject *op, PyObject *name)
{
    return PyObject_GenericGetAttr(op, name);
}

static PyMethodDef probe_methods[] = {
    {"hit", probe_hit, METH_NOARGS, NULL},
    {NULL},
};

static PyType_Slot probe_slots[] = {
    {Py_tp_getattro, probe_getattro},
    {Py_tp_methods, probe_methods},
    {0, NULL},
};

static PyType_Spec probe_spec = {
    "t_handover.Probe", sizeof(Probe), 0, Py_TPFLAGS_DEFAULT, probe_slots,
};

static PyStructSequence_Field pair_fields[] = {
    {"count", NULL},
    {"ratio", NULL},
    {NULL, NULL},
};

static PyStructSequence_Desc pair_desc = {"t_handover.Pair", NULL, pair_fields, 2};

static PyMethodDef methods[] = {
    {"fresh", fresh, METH_O, NULL},
    {"with_held", with_held, METH_NOARGS, NULL},
    {"held_is", held_is, METH_O, NULL},
    {"get_held", get_held, METH_NOARGS, NULL},
    {"cached", cached, METH_NOARGS, NULL},
    {"cached_is", cached_is, METH_O, NULL},
    {"pair", pair, METH_O, NULL},
    {"counter", counter, METH_O, NULL},
    {"keyword", (PyCFunction)(void (*)(void))keyword, METH_VARARGS | METH_KEYWORDS, NULL},
    {"numbers", numbers, METH_O, NULL},
    {NULL},
};

static int
exec_module(PyObject *module)
{
    held = PyBytes_FromString("held");
    cache = Py_BuildValue("(sd)", "cached", 4.5);
    Pair = PyStructSequence_NewType(&pair_desc);
    Counter_Type = (PyTypeObject *)PyType_FromModuleAndSpec(module, &counter_spec, NULL);
    if (held == NULL || cache == NULL || Pair == NULL || Counter_Type == NULL) {
        return -1;
    }
    PyObject *probe = PyType_FromModuleAndSpec(module, &probe_spec, NULL);
    if (probe == NULL) {
        return -1;
    }
    return PyModule_Add(module, "Probe", probe);
}

static PyModuleDef_Slot slots[] = {
    {Py_mod_exec, exec_module},
    {Py_mod_multiple_interpreters, Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED},
    {0, NULL},
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_handover", NULL, 0, methods, slots,
};

PyMODINIT_FUNC
PyInit_t_handover(void)
{
    return PyModuleDef_Init(&module_def);
}
