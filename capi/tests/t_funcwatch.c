/* Function watchers (PyFunction_AddWatcher: create, modify and destroy events, failing
   callbacks reported as unraisable) and PyFunction_SetVectorcall (calls of the function go
   through the C entry). */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static PyObject *events = NULL;
static int fail_next = 0;

static const char *
event_name(PyFunction_WatchEvent event)
{
    switch (event) {
    case PyFunction_EVENT_CREATE:
        return "create";
    case PyFunction_EVENT_DESTROY:
        return "destroy";
    case PyFunction_EVENT_MODIFY_CODE:
        return "modify_code";
    case PyFunction_EVENT_MODIFY_DEFAULTS:
        return "modify_defaults";
    case PyFunction_EVENT_MODIFY_KWDEFAULTS:
        return "modify_kwdefaults";
    case PyFunction_EVENT_MODIFY_QUALNAME:
        return "modify_qualname";
    }
    return "?";
}

static int
record(int id, PyFunction_WatchEvent event, PyFunctionObject *func, PyObject *new_value)
{
    if (events == NULL) {
        return 0;
    }
    PyObject *name = PyObject_GetAttrString((PyObject *)func, "__qualname__");
    if (name == NULL) {
        return -1;
    }
    PyObject *shown = new_value == NULL ? Py_None : new_value;
    PyObject *entry = Py_BuildValue("(isNO)", id, event_name(event), name,
                                    event == PyFunction_EVENT_DESTROY ? Py_None : shown);
    if (entry == NULL) {
        return -1;
    }
    int status = PyList_Append(events, entry);
    Py_DECREF(entry);
    if (status < 0) {
        return -1;
    }
    if (fail_next) {
        fail_next = 0;
        PyErr_SetString(PyExc_RuntimeError, "watcher failed");
        return -1;
    }
    return 0;
}

static int
watcher_a(PyFunction_WatchEvent event, PyFunctionObject *func, PyObject *new_value)
{
    return record(0, event, func, new_value);
}

static int
watcher_b(PyFunction_WatchEvent event, PyFunctionObject *func, PyObject *new_value)
{
    return record(1, event, func, new_value);
}

static int
noop_watcher(PyFunction_WatchEvent event, PyFunctionObject *func, PyObject *new_value)
{
    return 0;
}

static PyObject *
add(PyObject *module, PyObject *which)
{
    long index = PyLong_AsLong(which);
    if (index == -1 && PyErr_Occurred()) {
        return NULL;
    }
    PyFunction_WatchCallback callback =
        index == 0 ? watcher_a : index == 1 ? watcher_b : noop_watcher;
    int id = PyFunction_AddWatcher(callback);
    if (id < 0) {
        return NULL;
    }
    return PyLong_FromLong(id);
}

static PyObject *
clear(PyObject *module, PyObject *id)
{
    long value = PyLong_AsLong(id);
    if (value == -1 && PyErr_Occurred()) {
        return NULL;
    }
    if (PyFunction_ClearWatcher((int)value) < 0) {
        return NULL;
    }
    Py_RETURN_NONE;
}

static PyObject *
start(PyObject *module, PyObject *unused)
{
    Py_XSETREF(events, PyList_New(0));
    if (events == NULL) {
        return NULL;
    }
    Py_RETURN_NONE;
}

static PyObject *
stop(PyObject *module, PyObject *unused)
{
    PyObject *taken = events;
    events = NULL;
    if (taken == NULL) {
        Py_RETURN_NONE;
    }
    return taken;
}

static PyObject *
fail(PyObject *module, PyObject *unused)
{
    fail_next = 1;
    Py_RETURN_NONE;
}

static PyObject *
set_defaults(PyObject *module, PyObject *args)
{
    PyObject *func, *defaults;
    if (!PyArg_ParseTuple(args, "OO", &func, &defaults)) {
        return NULL;
    }
    if (PyFunction_SetDefaults(func, defaults) < 0) {
        return NULL;
    }
    Py_RETURN_NONE;
}

static PyObject *
set_kwdefaults(PyObject *module, PyObject *args)
{
    PyObject *func, *defaults;
    if (!PyArg_ParseTuple(args, "OO", &func, &defaults)) {
        return NULL;
    }
    if (PyFunction_SetKwDefaults(func, defaults) < 0) {
        return NULL;
    }
    Py_RETURN_NONE;
}

static PyObject *
new_function(PyObject *module, PyObject *args)
{
    PyObject *code, *globals;
    if (!PyArg_ParseTuple(args, "OO", &code, &globals)) {
        return NULL;
    }
    return PyFunction_New(code, globals);
}

/* The vectorcall installed by set_vectorcall: returns (qualname, args, kwnames). */
static PyObject *
custom_vectorcall(PyObject *callable, PyObject *const *args, size_t nargsf, PyObject *kwnames)
{
    Py_ssize_t nargs = PyVectorcall_NARGS(nargsf);
    Py_ssize_t nkw = kwnames == NULL ? 0 : PyTuple_GET_SIZE(kwnames);
    PyObject *values = PyTuple_New(nargs + nkw);
    if (values == NULL) {
        return NULL;
    }
    for (Py_ssize_t i = 0; i < nargs + nkw; i++) {
        PyTuple_SET_ITEM(values, i, Py_NewRef(args[i]));
    }
    PyObject *name = PyObject_GetAttrString(callable, "__qualname__");
    if (name == NULL) {
        Py_DECREF(values);
        return NULL;
    }
    PyObject *result = Py_BuildValue("(sNON)", "vectorcall", name,
                                     kwnames == NULL ? Py_None : kwnames, values);
    return result;
}

static PyObject *
raising_vectorcall(PyObject *callable, PyObject *const *args, size_t nargsf, PyObject *kwnames)
{
    PyErr_SetString(PyExc_ValueError, "from the vectorcall");
    return NULL;
}

static PyObject *
set_vectorcall(PyObject *module, PyObject *args)
{
    PyObject *func;
    int raising = 0;
    if (!PyArg_ParseTuple(args, "O|p", &func, &raising)) {
        return NULL;
    }
    if (!PyFunction_Check(func)) {
        PyErr_SetString(PyExc_TypeError, "not a function");
        return NULL;
    }
    PyFunction_SetVectorcall((PyFunctionObject *)func,
                             raising ? raising_vectorcall : custom_vectorcall);
    Py_RETURN_NONE;
}

static PyObject *
vectorcall_call(PyObject *module, PyObject *args)
{
    PyObject *func, *arg;
    if (!PyArg_ParseTuple(args, "OO", &func, &arg)) {
        return NULL;
    }
    PyObject *stack[1] = {arg};
    return PyObject_Vectorcall(func, stack, 1, NULL);
}

static PyMethodDef methods[] = {
    {"add", add, METH_O, NULL},
    {"clear", clear, METH_O, NULL},
    {"start", start, METH_NOARGS, NULL},
    {"stop", stop, METH_NOARGS, NULL},
    {"fail", fail, METH_NOARGS, NULL},
    {"set_defaults", set_defaults, METH_VARARGS, NULL},
    {"set_kwdefaults", set_kwdefaults, METH_VARARGS, NULL},
    {"new_function", new_function, METH_VARARGS, NULL},
    {"set_vectorcall", set_vectorcall, METH_VARARGS, NULL},
    {"vectorcall_call", vectorcall_call, METH_VARARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_funcwatch", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_t_funcwatch(void)
{
    return PyModule_Create(&module_def);
}
