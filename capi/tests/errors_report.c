/* W7: reporting. PyErr_WriteUnraisable/FormatUnraisable (through sys.unraisablehook),
   PyErr_Print/PrintEx/Display/DisplayException (to a replaced sys.stderr, sys.last_* updates),
   PyTraceBack_Here/Print, PyErr_CheckSignals/SetInterrupt(Ex), _PyErr_ChainExceptions1,
   PyUnstable_Exc_PrepReraiseStar and the PyErr_Warn* family. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <signal.h>

static PyObject *
describe_pending(void)
{
    if (!PyErr_Occurred()) {
        Py_RETURN_NONE;
    }
    PyObject *exc = PyErr_GetRaisedException();
    PyObject *args = PyException_GetArgs(exc);
    PyObject *result = Py_BuildValue("(sO)", Py_TYPE(exc)->tp_name, args ? args : Py_None);
    Py_XDECREF(args);
    Py_DECREF(exc);
    return result;
}

static PyObject *
unraisable(PyObject *module, PyObject *args)
{
    int which;
    PyObject *obj;
    if (!PyArg_ParseTuple(args, "iO", &which, &obj)) {
        return NULL;
    }
    PyErr_SetString(PyExc_ValueError, "unraisable value");
    switch (which) {
    case 0:
        PyErr_WriteUnraisable(obj);
        break;
    case 1:
        PyErr_WriteUnraisable(NULL);
        break;
    case 2:
        PyErr_FormatUnraisable("Exception ignored in %s with %d", "formatted", 7);
        break;
    case 3:
        PyErr_FormatUnraisable(NULL);
        break;
    }
    return Py_BuildValue("i", PyErr_Occurred() == NULL);
}

static PyObject *
print_forms(PyObject *module, PyObject *args)
{
    int which;
    PyObject *exc;
    if (!PyArg_ParseTuple(args, "iO", &which, &exc)) {
        return NULL;
    }
    switch (which) {
    case 0:
        PyErr_SetRaisedException(Py_NewRef(exc));
        PyErr_Print();
        break;
    case 1:
        PyErr_SetRaisedException(Py_NewRef(exc));
        PyErr_PrintEx(0);
        break;
    case 2:
        PyErr_SetRaisedException(Py_NewRef(exc));
        PyErr_PrintEx(1);
        break;
    case 3: {
        PyObject *tb = PyException_GetTraceback(exc);
        PyErr_Display((PyObject *)Py_TYPE(exc), exc, tb);
        Py_XDECREF(tb);
        break;
    }
    case 4:
        PyErr_DisplayException(exc);
        break;
    case 5:
        PyErr_Display(NULL, exc, NULL);
        break;
    }
    return Py_BuildValue("i", PyErr_Occurred() == NULL);
}

static PyObject *
traceback_here(PyObject *module, PyObject *callable)
{
    PyObject *r = PyObject_CallNoArgs(callable);
    if (r != NULL) {
        return r;
    }
    PyFrameObject *frame = PyEval_GetFrame();
    int rc = PyTraceBack_Here(frame);
    return rc == 0 ? NULL : PyLong_FromLong(rc);
}

static PyObject *
traceback_print(PyObject *module, PyObject *args)
{
    PyObject *tb, *file;
    if (!PyArg_ParseTuple(args, "OO", &tb, &file)) {
        return NULL;
    }
    int rc = PyTraceBack_Print(tb, file);
    return Py_BuildValue("(iN)", rc, describe_pending());
}

static PyObject *
signals(PyObject *module, PyObject *arg)
{
    long which = PyLong_AsLong(arg);
    int rc = -7;
    switch (which) {
    case 0:
        rc = PyErr_CheckSignals();
        break;
    case 1:
        PyErr_SetInterrupt();
        rc = PyErr_CheckSignals();
        break;
    case 2:
        rc = PyErr_SetInterruptEx(SIGINT);
        rc = rc * 10 + PyErr_CheckSignals();
        break;
    case 3:
        rc = PyErr_SetInterruptEx(-1);
        break;
    case 4:
        rc = PyErr_SetInterruptEx(10000);
        break;
    case 5:
        rc = PyErr_SetInterruptEx(SIGUSR1);
        rc = rc * 10 + PyErr_CheckSignals();
        break;
    }
    return Py_BuildValue("(iN)", rc, describe_pending());
}

static PyObject *
chain1(PyObject *module, PyObject *arg)
{
    long which = PyLong_AsLong(arg);
    PyErr_SetString(PyExc_KeyError, "first");
    PyObject *first = PyErr_GetRaisedException();
    switch (which) {
    case 0:
        PyErr_SetString(PyExc_ValueError, "second");
        _PyErr_ChainExceptions1(first);
        break;
    case 1:
        _PyErr_ChainExceptions1(first);
        break;
    case 2:
        Py_DECREF(first);
        PyErr_SetString(PyExc_ValueError, "second");
        _PyErr_ChainExceptions1(NULL);
        break;
    }
    if (!PyErr_Occurred()) {
        Py_RETURN_NONE;
    }
    PyObject *exc = PyErr_GetRaisedException();
    PyObject *ctx = PyException_GetContext(exc);
    PyObject *result = Py_BuildValue("(OO)", exc, ctx ? ctx : Py_None);
    Py_XDECREF(ctx);
    Py_DECREF(exc);
    return result;
}

static PyObject *
prep_reraise(PyObject *module, PyObject *args)
{
    PyObject *orig, *excs;
    if (!PyArg_ParseTuple(args, "OO", &orig, &excs)) {
        return NULL;
    }
    PyObject *r = PyUnstable_Exc_PrepReraiseStar(orig, excs);
    if (r == NULL) {
        return Py_BuildValue("(sN)", "error", describe_pending());
    }
    return r;
}

static PyObject *
warn_forms(PyObject *module, PyObject *args)
{
    int which;
    PyObject *category, *extra;
    if (!PyArg_ParseTuple(args, "iOO", &which, &category, &extra)) {
        return NULL;
    }
    int rc = -7;
    switch (which) {
    case 0:
        rc = PyErr_WarnEx(category, "plain warning \xc3\xa9", 1);
        break;
    case 1:
        rc = PyErr_WarnEx(category, "level two", 2);
        break;
    case 2:
        rc = PyErr_WarnFormat(category, 1, "formatted %d %s %R", 3, "x", extra);
        break;
    case 3:
        rc = PyErr_WarnExplicit(category, "explicit", "some/file.py", 12, "some.module", NULL);
        break;
    case 4:
        rc = PyErr_WarnExplicit(category, "explicit registry", "other.py", 3, NULL, extra);
        break;
    case 5: {
        PyObject *msg = PyUnicode_FromString("object message");
        PyObject *fn = PyUnicode_FromString("obj.py");
        rc = PyErr_WarnExplicitObject(category, msg, fn, 5, NULL, NULL);
        Py_DECREF(msg);
        Py_DECREF(fn);
        break;
    }
    case 6:
        rc = PyErr_WarnExplicitFormat(category, "fmt.py", 8, "fmt.mod", NULL, "explicit %s %d", "format", 9);
        break;
    case 7:
        rc = PyErr_ResourceWarning(extra, 1, "unclosed %s", "thing");
        break;
    case 8:
        rc = PyErr_WarnEx(NULL, "default category", 1);
        break;
    case 9:
        rc = PyErr_WarnEx(category, "level zero", 0);
        break;
    }
    return Py_BuildValue("(iN)", rc, describe_pending());
}

static PyObject *
wakeup_fd(PyObject *module, PyObject *arg)
{
    int fd = (int)PyLong_AsLong(arg);
    int old = PySignal_SetWakeupFd(fd);
    return Py_BuildValue("(iN)", old, describe_pending());
}

static PyMethodDef methods[] = {
    {"unraisable", unraisable, METH_VARARGS, NULL},
    {"print_forms", print_forms, METH_VARARGS, NULL},
    {"traceback_here", traceback_here, METH_O, NULL},
    {"traceback_print", traceback_print, METH_VARARGS, NULL},
    {"signals", signals, METH_O, NULL},
    {"chain1", chain1, METH_O, NULL},
    {"prep_reraise", prep_reraise, METH_VARARGS, NULL},
    {"warn_forms", warn_forms, METH_VARARGS, NULL},
    {"wakeup_fd", wakeup_fd, METH_O, NULL},
    {NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "errors_report", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_errors_report(void)
{
    return PyModule_Create(&module_def);
}
