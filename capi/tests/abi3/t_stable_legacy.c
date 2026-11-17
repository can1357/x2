/* A stable-ABI module as wheels built for CPython 3.6+ ship it (psutil is cp36-abi3):
   limited API 3.6, single-phase initialization, a module definition whose header is what
   CPython <= 3.11 headers write (reference count 1, no ob_flags), and reference counting done
   inline on the whole 64-bit ob_refcnt word as those headers compile Py_INCREF/Py_DECREF.
   Built once against CPython's own headers and loaded by both interpreters (ADR 0078). */

#define Py_LIMITED_API 0x03060000
#define PY_SSIZE_T_CLEAN
#include <Python.h>

/* Py_INCREF/Py_DECREF of CPython <= 3.11 headers: arithmetic on the whole word, no
   immortality test, _Py_Dealloc at zero. */
#define LEGACY_INCREF(op) ((void)(((PyObject *)(op))->ob_refcnt_full++))
#define LEGACY_DECREF(op)                                        \
    do {                                                         \
        PyObject *legacy_op_ = (PyObject *)(op);                 \
        if (--legacy_op_->ob_refcnt_full == 0) {                 \
            _Py_Dealloc(legacy_op_);                             \
        }                                                        \
    } while (0)

static PyObject *LegacyError;

/* list_sizes(callback): builds a list in C, reads its size inline after each C API change,
   lets Python change it and reads the size of the list it gets back. */
static PyObject *
list_sizes(PyObject *self, PyObject *callback)
{
    Py_ssize_t sizes[7] = {0};
    PyObject *list = NULL, *item = NULL, *returned = NULL, *result = NULL;
    list = PyList_New(0);
    item = PyLong_FromLong(7);
    if (list == NULL || item == NULL) {
        goto done;
    }
    if (PyList_Append(list, item) < 0 || PyList_Append(list, item) < 0) {
        goto done;
    }
    sizes[0] = Py_SIZE(list);
    if (PyList_Insert(list, 0, item) < 0) {
        goto done;
    }
    sizes[1] = Py_SIZE(list);
    if (PyList_SetSlice(list, 0, 1, NULL) < 0) {
        goto done;
    }
    sizes[2] = Py_SIZE(list);
    returned = PyObject_CallFunctionObjArgs(callback, list, NULL);
    if (returned == NULL) {
        goto done;
    }
    sizes[3] = Py_SIZE(returned);
    sizes[4] = PyList_Size(returned);
    sizes[5] = Py_SIZE(list);
    if (PyList_SetSlice(list, 0, PyList_Size(list), NULL) < 0) {
        goto done;
    }
    sizes[6] = Py_SIZE(list);
    result = Py_BuildValue("(nnnnnnn)", sizes[0], sizes[1], sizes[2], sizes[3], sizes[4],
                           sizes[5], sizes[6]);
done:
    Py_XDECREF(returned);
    Py_XDECREF(item);
    Py_XDECREF(list);
    return result;
}

/* tuple_size(t): Py_SIZE of a tuple read inline. */
static PyObject *
tuple_size(PyObject *self, PyObject *arg)
{
    if (!PyTuple_Check(arg)) {
        PyErr_SetString(PyExc_TypeError, "tuple expected");
        return NULL;
    }
    return PyLong_FromSsize_t(Py_SIZE(arg));
}

/* legacy_refs(obj): balanced whole-word reference counting on an argument, a fresh object,
   None and a fresh object released to zero; returns the argument (new reference). */
static PyObject *
legacy_refs(PyObject *self, PyObject *arg)
{
    LEGACY_INCREF(arg);
    LEGACY_INCREF(arg);
    LEGACY_DECREF(arg);
    LEGACY_INCREF(Py_None);
    LEGACY_DECREF(Py_None);
    PyObject *fresh = PyUnicode_FromString("temporary");
    if (fresh == NULL) {
        LEGACY_DECREF(arg);
        return NULL;
    }
    LEGACY_INCREF(fresh);
    LEGACY_DECREF(fresh);
    LEGACY_DECREF(fresh);
    PyObject *tuple = PyTuple_New(1);
    if (tuple == NULL) {
        LEGACY_DECREF(arg);
        return NULL;
    }
    LEGACY_INCREF(arg);
    PyTuple_SetItem(tuple, 0, arg);
    LEGACY_DECREF(tuple);
    return arg;
}

/* types(obj): Py_TYPE read inline, compared with the exported type objects. */
static PyObject *
types(PyObject *self, PyObject *arg)
{
    const char *kind = "other";
    if (Py_TYPE(arg) == &PyList_Type) {
        kind = "list";
    }
    else if (Py_TYPE(arg) == &PyLong_Type) {
        kind = "int";
    }
    else if (Py_TYPE(arg) == &PyUnicode_Type) {
        kind = "str";
    }
    else if (arg == Py_None) {
        kind = "None";
    }
    else if (PyObject_TypeCheck(arg, &PyDict_Type)) {
        kind = "dict or subclass";
    }
    return Py_BuildValue("(si)", kind, PyType_GetFlags(Py_TYPE(arg)) & Py_TPFLAGS_LONG_SUBCLASS ? 1 : 0);
}

/* parse(text, number, data): argument parsing and building with the limited API. */
static PyObject *
parse(PyObject *self, PyObject *args, PyObject *kwargs)
{
    static char *keywords[] = {"text", "number", "data", NULL};
    const char *text;
    Py_ssize_t text_length;
    int number = 3;
    const char *data = NULL;
    Py_ssize_t data_length = 0;
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "s#|iy#:parse", keywords, &text, &text_length,
                                     &number, &data, &data_length)) {
        return NULL;
    }
    if (number < 0) {
        PyErr_Format(LegacyError, "negative number %d for %s", number, text);
        return NULL;
    }
    return Py_BuildValue("{s:s#,s:i,s:n}", "text", text, text_length, "number", number,
                         "data", data_length);
}

/* call(callable, *args): calls back into Python. */
static PyObject *
call(PyObject *self, PyObject *args)
{
    PyObject *callable = PyTuple_GetItem(args, 0);
    if (callable == NULL) {
        return NULL;
    }
    PyObject *rest = PyTuple_GetSlice(args, 1, PyTuple_Size(args));
    if (rest == NULL) {
        return NULL;
    }
    PyObject *result = PyObject_Call(callable, rest, NULL);
    Py_DECREF(rest);
    return result;
}

static PyMethodDef legacy_methods[] = {
    {"list_sizes", list_sizes, METH_O, "list_sizes(callback)"},
    {"tuple_size", tuple_size, METH_O, NULL},
    {"legacy_refs", legacy_refs, METH_O, NULL},
    {"types", types, METH_O, NULL},
    {"parse", (PyCFunction)(void (*)(void))parse, METH_VARARGS | METH_KEYWORDS, NULL},
    {"call", call, METH_VARARGS, NULL},
    {NULL, NULL, 0, NULL},
};

/* PyModuleDef_HEAD_INIT of CPython <= 3.11: reference count 1, no type, no flags. */
static struct PyModuleDef legacy_module = {
    {{{1}, NULL}, NULL, 0, NULL},
    "t_stable_legacy",
    "A cp36-abi3 style module.",
    -1,
    legacy_methods,
    NULL,
    NULL,
    NULL,
    NULL,
};

PyMODINIT_FUNC
PyInit_t_stable_legacy(void)
{
    PyObject *module = PyModule_Create(&legacy_module);
    if (module == NULL) {
        return NULL;
    }
    LegacyError = PyErr_NewException("t_stable_legacy.LegacyError", PyExc_ValueError, NULL);
    if (LegacyError == NULL) {
        Py_DECREF(module);
        return NULL;
    }
    Py_INCREF(LegacyError);
    if (PyModule_AddObject(module, "LegacyError", LegacyError) < 0
        || PyModule_AddIntConstant(module, "LIMITED_API", Py_LIMITED_API) < 0
        || PyModule_AddStringConstant(module, "STYLE", "single-phase") < 0) {
        Py_DECREF(LegacyError);
        Py_DECREF(module);
        return NULL;
    }
    return module;
}
