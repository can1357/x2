/* The error indicator across the boundary: raising builtin and new exception classes,
   PyErr_Format conversions, chaining (cause/context/notes), Fetch/Restore and
   GetRaisedException/SetRaisedException, matching, warnings, and the SystemErrors for a
   NULL result without an exception and a result with an exception set. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static PyObject *CustomError;
static PyObject *SubError;

static PyObject *
raise_kind(PyObject *module, PyObject *arg)
{
    long which = PyLong_AsLong(arg);
    if (which == -1 && PyErr_Occurred()) {
        return NULL;
    }
    switch (which) {
    case 0:
        PyErr_SetString(PyExc_ValueError, "plain message");
        return NULL;
    case 1:
        PyErr_SetObject(PyExc_KeyError, arg);
        return NULL;
    case 2:
        PyErr_SetNone(PyExc_StopIteration);
        return NULL;
    case 3: {
        PyObject *text = PyUnicode_FromString("\xe2\x98\xba");
        if (text == NULL) {
            return NULL;
        }
        PyErr_Format(PyExc_TypeError, "fmt %d %ld %zd %s %c %x %R %S %U %A %% %.3s %5d|%-4s|",
                     -1, 123456789L, (Py_ssize_t)-5, "str", 'c', 255, arg, arg, text, text,
                     "abcdef", 42, "ab");
        Py_DECREF(text);
        return NULL;
    }
    case 4:
        PyErr_SetString(CustomError, "custom");
        return NULL;
    case 5:
        PyErr_SetObject(SubError, Py_BuildValue("(si)", "sub", 5));
        return NULL;
    case 6:
        PyErr_NoMemory();
        return NULL;
    case 7:
        errno = 2;
        PyErr_SetFromErrno(PyExc_OSError);
        return NULL;
    case 8:
        errno = 13;
        PyErr_SetFromErrnoWithFilename(PyExc_OSError, "some/path");
        return NULL;
    case 9:
        PyErr_BadArgument();
        return NULL;
    case 10:
        PyErr_SetString(PyExc_ZeroDivisionError, "\xc3\xa9 non-ascii");
        return NULL;
    default:
        return PyErr_Format(PyExc_RuntimeError, "unknown %ld", which);
    }
}

static PyObject *
null_without_error(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    return NULL;
}

static PyObject *
result_with_error(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    PyErr_SetString(PyExc_ValueError, "left behind");
    return Py_NewRef(Py_None);
}

static PyObject *
chain(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    PyErr_SetString(PyExc_KeyError, "inner");
    PyObject *inner = PyErr_GetRaisedException();
    PyErr_SetString(PyExc_ValueError, "outer");
    PyObject *outer = PyErr_GetRaisedException();
    PyException_SetCause(outer, Py_NewRef(inner));
    PyException_SetContext(outer, inner);
    PyObject *note = PyUnicode_FromString("added from C");
    if (note == NULL || PyObject_CallMethod(outer, "add_note", "O", note) == NULL) {
        Py_XDECREF(note);
        Py_DECREF(outer);
        return NULL;
    }
    Py_DECREF(note);
    PyErr_SetRaisedException(outer);
    return NULL;
}

static PyObject *
fetch_restore(PyObject *module, PyObject *callable)
{
    PyObject *result = PyObject_CallNoArgs(callable);
    if (result != NULL) {
        return result;
    }
    PyObject *type, *value, *tb;
    PyErr_Fetch(&type, &value, &tb);
    PyErr_NormalizeException(&type, &value, &tb);
    int has_tb = tb != NULL;
    PyObject *summary = Py_BuildValue("(sOi)", ((PyTypeObject *)type)->tp_name,
                                      value ? PyObject_GetAttrString(value, "args") : Py_None,
                                      has_tb);
    PyErr_Restore(type, value, tb);
    PyObject *occurred = PyErr_Occurred();
    int matches = PyErr_ExceptionMatches(PyExc_LookupError);
    int given = PyErr_GivenExceptionMatches(occurred, PyExc_Exception);
    PyErr_Clear();
    if (summary == NULL) {
        return NULL;
    }
    return Py_BuildValue("(Nii)", summary, matches, given);
}

static PyObject *
catch_and_replace(PyObject *module, PyObject *callable)
{
    PyObject *result = PyObject_CallNoArgs(callable);
    if (result != NULL) {
        return result;
    }
    if (!PyErr_ExceptionMatches(PyExc_ArithmeticError)) {
        return NULL;
    }
    PyObject *raised = PyErr_GetRaisedException();
    PyErr_Format(PyExc_RuntimeError, "replaced %S", raised);
    _PyErr_ChainExceptions1(raised);
    return NULL;
}

static PyObject *
warn(PyObject *module, PyObject *arg)
{
    long level = PyLong_AsLong(arg);
    if (level == -1 && PyErr_Occurred()) {
        return NULL;
    }
    if (PyErr_WarnEx(PyExc_UserWarning, "careful from C", 1) < 0) {
        return NULL;
    }
    if (PyErr_WarnFormat(PyExc_DeprecationWarning, 1, "old api %ld", level) < 0) {
        return NULL;
    }
    Py_RETURN_NONE;
}

static PyObject *
exception_api(PyObject *module, PyObject *exc)
{
    PyObject *args = PyException_GetArgs(exc);
    PyObject *cause = PyException_GetCause(exc);
    PyObject *context = PyException_GetContext(exc);
    PyObject *tb = PyException_GetTraceback(exc);
    PyObject *result = Py_BuildValue("(OOOi)", args ? args : Py_None, cause ? cause : Py_None,
                                     context ? context : Py_None, tb != NULL);
    Py_XDECREF(args);
    Py_XDECREF(cause);
    Py_XDECREF(context);
    Py_XDECREF(tb);
    return result;
}

static PyObject *
unicode_error(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    PyObject *exc = PyUnicodeDecodeError_Create("utf-8", "a\xffz", 3, 1, 2, "bad byte");
    if (exc == NULL) {
        return NULL;
    }
    Py_ssize_t start = -1, end = -1;
    PyUnicodeDecodeError_GetStart(exc, &start);
    PyUnicodeDecodeError_GetEnd(exc, &end);
    PyObject *reason = PyUnicodeDecodeError_GetReason(exc);
    PyObject *result = Py_BuildValue("(OnnN)", exc, start, end, reason);
    Py_DECREF(exc);
    return result;
}

static PyMethodDef methods[] = {
    {"raise_kind", raise_kind, METH_O, NULL},
    {"null_without_error", null_without_error, METH_NOARGS, NULL},
    {"result_with_error", result_with_error, METH_NOARGS, NULL},
    {"chain", chain, METH_NOARGS, NULL},
    {"fetch_restore", fetch_restore, METH_O, NULL},
    {"catch_and_replace", catch_and_replace, METH_O, NULL},
    {"warn", warn, METH_O, NULL},
    {"exception_api", exception_api, METH_O, NULL},
    {"unicode_error", unicode_error, METH_NOARGS, NULL},
    {NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_errors", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_t_errors(void)
{
    PyObject *module = PyModule_Create(&module_def);
    if (module == NULL) {
        return NULL;
    }
    CustomError = PyErr_NewExceptionWithDoc("t_errors.CustomError", "A custom error.",
                                            PyExc_Exception, NULL);
    if (CustomError == NULL) {
        goto error;
    }
    PyObject *bases = PyTuple_Pack(2, CustomError, PyExc_LookupError);
    if (bases == NULL) {
        goto error;
    }
    SubError = PyErr_NewException("t_errors.SubError", bases, NULL);
    Py_DECREF(bases);
    if (SubError == NULL) {
        goto error;
    }
    if (PyModule_AddObjectRef(module, "CustomError", CustomError) < 0 ||
        PyModule_AddObjectRef(module, "SubError", SubError) < 0) {
        goto error;
    }
    return module;
error:
    Py_DECREF(module);
    return NULL;
}
