/* C functions called from hot loops that change memory the loop read just before the call
 * (a list item, an instance attribute, a dict entry, a global): a traced C call must not let
 * the trace keep the values it loaded before the call (ADR 0125, docs/design/jit-c-calls.md). */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

/* lst[0] += 1 through PyList_SetItem. */
static PyObject *
bump_item(PyObject *self, PyObject *lst)
{
    PyObject *item = PyList_GetItem(lst, 0);
    if (item == NULL) {
        return NULL;
    }
    long value = PyLong_AsLong(item);
    if (value == -1 && PyErr_Occurred()) {
        return NULL;
    }
    PyObject *next = PyLong_FromLong(value + 1);
    if (next == NULL || PyList_SetItem(lst, 0, next) < 0) {
        return NULL;
    }
    Py_RETURN_NONE;
}

/* obj.x += 1 through PyObject_SetAttr. */
static PyObject *
bump_attr(PyObject *self, PyObject *obj)
{
    PyObject *item = PyObject_GetAttrString(obj, "x");
    if (item == NULL) {
        return NULL;
    }
    long value = PyLong_AsLong(item);
    Py_DECREF(item);
    if (value == -1 && PyErr_Occurred()) {
        return NULL;
    }
    PyObject *next = PyLong_FromLong(value + 1);
    if (next == NULL) {
        return NULL;
    }
    int failed = PyObject_SetAttrString(obj, "x", next);
    Py_DECREF(next);
    if (failed < 0) {
        return NULL;
    }
    Py_RETURN_NONE;
}

/* The second argument stored at key "k" of the dict first argument (METH_FASTCALL). */
static PyObject *
store_key(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    if (nargs != 2) {
        PyErr_SetString(PyExc_TypeError, "store_key(d, v)");
        return NULL;
    }
    if (PyDict_SetItemString(args[0], "k", args[1]) < 0) {
        return NULL;
    }
    Py_RETURN_NONE;
}

/* Calls the callable it is given (re-entering Python from the traced C call). */
static PyObject *
call_back(PyObject *self, PyObject *callable)
{
    return PyObject_CallNoArgs(callable);
}

/* Raises ValueError for multiples of 7, else returns the argument. */
static PyObject *
check(PyObject *self, PyObject *arg)
{
    long value = PyLong_AsLong(arg);
    if (value == -1 && PyErr_Occurred()) {
        return NULL;
    }
    if (value % 7 == 0) {
        PyErr_Format(PyExc_ValueError, "multiple of 7: %ld", value);
        return NULL;
    }
    return Py_NewRef(arg);
}

/* The name of the type of `self` (the module, or a subclass after `__class__` changed). */
static PyObject *
self_type(PyObject *self, PyObject *unused)
{
    return PyUnicode_FromString(Py_TYPE(self)->tp_name);
}

/* The number of positional arguments plus the sum of the int ones (METH_VARARGS). */
static PyObject *
count_args(PyObject *self, PyObject *args)
{
    Py_ssize_t n = PyTuple_GET_SIZE(args);
    long total = (long)n;
    for (Py_ssize_t i = 0; i < n; i++) {
        PyObject *item = PyTuple_GET_ITEM(args, i);
        if (PyLong_Check(item)) {
            total += PyLong_AsLong(item);
        }
    }
    return PyLong_FromLong(total);
}

/* A counter whose methods use each calling convention, called through method descriptors. */
typedef struct {
    PyObject_HEAD
    long value;
} Counter;

static PyObject *
counter_inc(PyObject *self, PyObject *unused)
{
    return PyLong_FromLong(++((Counter *)self)->value);
}

static PyObject *
counter_add(PyObject *self, PyObject *arg)
{
    long step = PyLong_AsLong(arg);
    if (step == -1 && PyErr_Occurred()) {
        return NULL;
    }
    ((Counter *)self)->value += step;
    return PyLong_FromLong(((Counter *)self)->value);
}

static PyObject *
counter_addv(PyObject *self, PyObject *args)
{
    long a = 0, b = 0;
    if (!PyArg_ParseTuple(args, "l|l", &a, &b)) {
        return NULL;
    }
    ((Counter *)self)->value += a + b;
    return PyLong_FromLong(((Counter *)self)->value);
}

static PyObject *
counter_addf(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    long total = 0;
    for (Py_ssize_t i = 0; i < nargs; i++) {
        long step = PyLong_AsLong(args[i]);
        if (step == -1 && PyErr_Occurred()) {
            return NULL;
        }
        total += step;
    }
    ((Counter *)self)->value += total;
    return PyLong_FromLong(((Counter *)self)->value);
}

static PyMethodDef counter_methods[] = {
    {"inc", counter_inc, METH_NOARGS, NULL},
    {"add", counter_add, METH_O, NULL},
    {"addv", counter_addv, METH_VARARGS, NULL},
    {"addf", _PyCFunction_CAST(counter_addf), METH_FASTCALL, NULL},
    {NULL},
};

static PyType_Slot counter_slots[] = {
    {Py_tp_methods, counter_methods},
    {0, NULL},
};

static PyType_Spec counter_spec = {
    "t_trace_foreign.Counter", sizeof(Counter), 0,
    Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE, counter_slots,
};

static PyMethodDef methods[] = {
    {"bump_item", bump_item, METH_O, NULL},
    {"bump_attr", bump_attr, METH_O, NULL},
    {"store_key", _PyCFunction_CAST(store_key), METH_FASTCALL, NULL},
    {"call_back", call_back, METH_O, NULL},
    {"check", check, METH_O, NULL},
    {"self_type", self_type, METH_NOARGS, NULL},
    {"count_args", count_args, METH_VARARGS, NULL},
    {NULL},
};

static int
exec_module(PyObject *module)
{
    PyObject *counter = PyType_FromModuleAndSpec(module, &counter_spec, NULL);
    if (counter == NULL) {
        return -1;
    }
    return PyModule_Add(module, "Counter", counter);
}

static PyModuleDef_Slot slots[] = {
    {Py_mod_exec, exec_module},
    {Py_mod_multiple_interpreters, Py_MOD_PER_INTERPRETER_GIL_SUPPORTED},
    {0, NULL},
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_trace_foreign", NULL, 0, methods, slots,
};

PyMODINIT_FUNC
PyInit_t_trace_foreign(void)
{
    return PyModuleDef_Init(&module_def);
}
