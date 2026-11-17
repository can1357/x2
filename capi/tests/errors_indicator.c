/* W7: the error indicator. PyErr_Set* argument forms, PyErr_Occurred identity,
   Fetch/Restore/NormalizeException on lazy and instance values, Get/SetRaisedException,
   Get/SetHandledException and Get/SetExcInfo inside an except block, ExceptionMatches and
   GivenExceptionMatches with classes, instances and nested tuples, NoMemory, BadArgument,
   BadInternalCall, _PyErr_BadInternalCall and PyExceptionClass_Name. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

/* (type name, args or None) of the pending exception, which is cleared; None if none. */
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
set_object(PyObject *module, PyObject *args)
{
    PyObject *type, *value;
    if (!PyArg_ParseTuple(args, "OO", &type, &value)) {
        return NULL;
    }
    PyErr_SetObject(type, value == Py_Ellipsis ? NULL : value);
    PyObject *occurred = PyErr_Occurred();
    const char *name = occurred ? ((PyTypeObject *)occurred)->tp_name : "-";
    PyObject *exc = PyErr_GetRaisedException();
    PyObject *same = exc == value ? Py_True : Py_False;
    PyObject *exc_args = exc ? PyException_GetArgs(exc) : NULL;
    PyObject *result = Py_BuildValue("(ssOO)", name, exc ? Py_TYPE(exc)->tp_name : "-",
                                     exc_args ? exc_args : Py_None, same);
    Py_XDECREF(exc_args);
    Py_XDECREF(exc);
    return result;
}

static PyObject *
set_none_string(PyObject *module, PyObject *type)
{
    PyErr_SetNone(type);
    PyObject *first = describe_pending();
    PyErr_SetString(type, "caf\xc3\xa9 \xe2\x82\xac");
    PyObject *second = describe_pending();
    return Py_BuildValue("(NN)", first, second);
}

static PyObject *
occurred_identity(PyObject *module, PyObject *type)
{
    PyObject *before = PyErr_Occurred();
    PyErr_SetString(type, "x");
    PyObject *occurred = PyErr_Occurred();
    int is_type = occurred == type;
    int matches = PyErr_ExceptionMatches(type);
    PyErr_Clear();
    PyObject *after = PyErr_Occurred();
    return Py_BuildValue("(iiii)", before == NULL, is_type, matches, after == NULL);
}

/* Fetch after a lazily set exception, then Restore with (type, NULL, NULL) and fetch again. */
static PyObject *
fetch_forms(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    PyObject *type, *value, *tb;
    PyErr_SetString(PyExc_KeyError, "k");
    PyErr_Fetch(&type, &value, &tb);
    PyObject *first = Py_BuildValue("(ssi)", ((PyTypeObject *)type)->tp_name,
                                    value ? Py_TYPE(value)->tp_name : "NULL", tb != NULL);
    Py_XDECREF(type);
    Py_XDECREF(value);
    Py_XDECREF(tb);

    PyErr_Restore(Py_NewRef(PyExc_ValueError), NULL, NULL);
    PyErr_Fetch(&type, &value, &tb);
    PyObject *second = Py_BuildValue("(ssi)", ((PyTypeObject *)type)->tp_name,
                                     value ? Py_TYPE(value)->tp_name : "NULL", tb != NULL);
    PyObject *value_args = value && PyExceptionInstance_Check(value) ? PyException_GetArgs(value) : NULL;
    Py_XDECREF(type);
    Py_XDECREF(value);
    Py_XDECREF(tb);

    PyErr_Restore(Py_NewRef(PyExc_ValueError), PyUnicode_FromString("as value"), NULL);
    PyObject *third = describe_pending();

    PyErr_Restore(Py_NewRef(PyExc_OSError), Py_BuildValue("(is)", 2, "two"), NULL);
    PyObject *fourth = describe_pending();

    PyErr_Restore(NULL, NULL, NULL);
    int nothing = PyErr_Occurred() == NULL;

    PyErr_Fetch(&type, &value, &tb);
    int all_null = type == NULL && value == NULL && tb == NULL;
    return Py_BuildValue("(NNNNNi)", first, second,
                         value_args ? value_args : Py_NewRef(Py_None), third, fourth,
                         nothing + 2 * all_null);
}

static PyObject *
normalize_forms(PyObject *module, PyObject *args)
{
    PyObject *type, *value;
    if (!PyArg_ParseTuple(args, "OO", &type, &value)) {
        return NULL;
    }
    PyObject *t = Py_NewRef(type);
    PyObject *v = value == Py_Ellipsis ? NULL : Py_NewRef(value);
    PyObject *tb = NULL;
    PyErr_NormalizeException(&t, &v, &tb);
    PyObject *pending = describe_pending();
    PyObject *v_args = v && PyExceptionInstance_Check(v) ? PyException_GetArgs(v) : NULL;
    PyObject *result = Py_BuildValue("(ssONi)",
                                     t ? (PyType_Check(t) ? ((PyTypeObject *)t)->tp_name : "non-type") : "NULL",
                                     v ? Py_TYPE(v)->tp_name : "NULL",
                                     v_args ? v_args : Py_None, pending, tb != NULL);
    Py_XDECREF(v_args);
    Py_XDECREF(t);
    Py_XDECREF(v);
    Py_XDECREF(tb);
    return result;
}

static PyObject *
raised_roundtrip(PyObject *module, PyObject *callable)
{
    PyObject *none_before = PyErr_GetRaisedException();
    PyObject *r = PyObject_CallNoArgs(callable);
    if (r != NULL) {
        return r;
    }
    PyObject *exc = PyErr_GetRaisedException();
    int cleared = PyErr_Occurred() == NULL;
    PyObject *tb = PyException_GetTraceback(exc);
    int has_tb = tb != NULL;
    Py_XDECREF(tb);
    PyErr_SetRaisedException(Py_NewRef(exc));
    int same = PyErr_Occurred() == (PyObject *)Py_TYPE(exc);
    PyObject *again = PyErr_GetRaisedException();
    int identical = again == exc;
    Py_DECREF(again);
    PyErr_SetRaisedException(NULL);
    int still_clear = PyErr_Occurred() == NULL;
    PyObject *result = Py_BuildValue("(isiiiii)", none_before == NULL, Py_TYPE(exc)->tp_name,
                                     cleared, has_tb, same, identical, still_clear);
    Py_DECREF(exc);
    return result;
}

static PyObject *
handled(PyObject *module, PyObject *replacement)
{
    PyObject *current = PyErr_GetHandledException();
    PyObject *type, *value, *tb;
    PyErr_GetExcInfo(&type, &value, &tb);
    PyObject *info = Py_BuildValue("(sss)",
                                   type ? (PyType_Check(type) ? ((PyTypeObject *)type)->tp_name : Py_TYPE(type)->tp_name) : "NULL",
                                   value ? Py_TYPE(value)->tp_name : "NULL",
                                   tb ? Py_TYPE(tb)->tp_name : "NULL");
    int same = current == value;
    if (replacement != Py_None) {
        PyErr_SetHandledException(replacement);
    }
    else {
        PyErr_SetExcInfo(type, value, tb);
        type = value = tb = NULL;
    }
    Py_XDECREF(type);
    Py_XDECREF(value);
    Py_XDECREF(tb);
    PyObject *result = Py_BuildValue("(sNi)", current ? Py_TYPE(current)->tp_name : "NULL", info,
                                     same);
    Py_XDECREF(current);
    return result;
}

static PyObject *
clear_handled(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    PyErr_SetHandledException(NULL);
    PyObject *after = PyErr_GetHandledException();
    int none = after == NULL;
    Py_XDECREF(after);
    PyErr_SetExcInfo(NULL, NULL, NULL);
    after = PyErr_GetHandledException();
    none += 2 * (after == NULL);
    Py_XDECREF(after);
    return PyLong_FromLong(none);
}

static PyObject *
given_matches(PyObject *module, PyObject *args)
{
    PyObject *given, *exc;
    if (!PyArg_ParseTuple(args, "OO", &given, &exc)) {
        return NULL;
    }
    int r = PyErr_GivenExceptionMatches(given == Py_Ellipsis ? NULL : given,
                                        exc == Py_Ellipsis ? NULL : exc);
    PyObject *pending = describe_pending();
    return Py_BuildValue("(iN)", r, pending);
}

static PyObject *
pending_matches(PyObject *module, PyObject *args)
{
    PyObject *raise, *exc;
    if (!PyArg_ParseTuple(args, "OO", &raise, &exc)) {
        return NULL;
    }
    int before = PyErr_ExceptionMatches(exc);
    PyErr_SetNone(raise);
    int r = PyErr_ExceptionMatches(exc);
    PyErr_Clear();
    return Py_BuildValue("(ii)", before, r);
}

static PyObject *
canned(PyObject *module, PyObject *arg)
{
    long which = PyLong_AsLong(arg);
    if (which == -1 && PyErr_Occurred()) {
        return NULL;
    }
    PyObject *ret = NULL;
    int iret = 0;
    switch (which) {
    case 0:
        ret = PyErr_NoMemory();
        break;
    case 1:
        iret = PyErr_BadArgument();
        break;
    case 2:
        PyErr_BadInternalCall();
        break;
    case 3:
        _PyErr_BadInternalCall("Objects/somefile.c", 42);
        break;
    case 4:
        PyErr_SetString(PyExc_TypeError, "first");
        ret = PyErr_NoMemory();
        break;
    case 5:
        PyErr_SetString(PyExc_TypeError, "first");
        PyErr_SetString(PyExc_ValueError, "second replaces");
        break;
    default:
        Py_RETURN_NONE;
    }
    PyObject *pending = describe_pending();
    return Py_BuildValue("(iiN)", ret == NULL, iret, pending);
}

static PyObject *
class_name(PyObject *module, PyObject *cls)
{
    return PyUnicode_FromString(PyExceptionClass_Name(cls));
}

static PyObject *
format_forms(PyObject *module, PyObject *arg)
{
    PyObject *r = PyErr_Format(PyExc_ValueError, "%s=%d (%R) [%5.2s] %U", "x", -7, arg, "abcdef", arg);
    PyObject *first = describe_pending();
    PyErr_Format(PyExc_KeyError, "only text");
    PyObject *second = describe_pending();
    PyErr_Format(PyExc_UnicodeError, "%c%c", 0x263a, 'z');
    PyObject *third = describe_pending();
    return Py_BuildValue("(iNNN)", r == NULL, first, second, third);
}

static PyMethodDef methods[] = {
    {"set_object", set_object, METH_VARARGS, NULL},
    {"set_none_string", set_none_string, METH_O, NULL},
    {"occurred_identity", occurred_identity, METH_O, NULL},
    {"fetch_forms", fetch_forms, METH_NOARGS, NULL},
    {"normalize_forms", normalize_forms, METH_VARARGS, NULL},
    {"raised_roundtrip", raised_roundtrip, METH_O, NULL},
    {"handled", handled, METH_O, NULL},
    {"clear_handled", clear_handled, METH_NOARGS, NULL},
    {"given_matches", given_matches, METH_VARARGS, NULL},
    {"pending_matches", pending_matches, METH_VARARGS, NULL},
    {"canned", canned, METH_O, NULL},
    {"class_name", class_name, METH_O, NULL},
    {"format_forms", format_forms, METH_O, NULL},
    {NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "errors_indicator", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_errors_indicator(void)
{
    return PyModule_Create(&module_def);
}
