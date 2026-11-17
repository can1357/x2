/* W8: Py_BuildValue / Py_VaBuildValue for every unit and container shape (with the N
   reference rules on failure paths), PyTuple_Pack, and the format and object-argument call
   functions (PyObject_CallFunction/CallMethod/CallFunctionObjArgs/CallMethodObjArgs). */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <wchar.h>

#define ADD(list, expr)                                                                          \
    do {                                                                                         \
        PyObject *_item = (expr);                                                                \
        if (_item == NULL) {                                                                     \
            PyObject *_exc = PyErr_GetRaisedException();                                         \
            _item = PyUnicode_FromFormat("!! %T: %S", _exc, _exc);                               \
            Py_DECREF(_exc);                                                                     \
        }                                                                                        \
        if (_item == NULL || PyList_Append((list), _item) < 0) {                                 \
            Py_XDECREF(_item);                                                                   \
            Py_DECREF(list);                                                                     \
            return NULL;                                                                         \
        }                                                                                        \
        Py_DECREF(_item);                                                                        \
    } while (0)

static PyObject *
make_object(void *arg)
{
    return PyUnicode_FromString((const char *)arg);
}

static PyObject *
fail_object(void *arg)
{
    PyErr_SetString(PyExc_KeyError, (const char *)arg);
    return NULL;
}

static PyObject *
va_build(const char *format, ...)
{
    va_list va;
    va_start(va, format);
    PyObject *result = Py_VaBuildValue(format, va);
    va_end(va);
    return result;
}

static PyObject *
build_matrix(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    PyObject *l = PyList_New(0);
    if (l == NULL) {
        return NULL;
    }
    Py_complex z = {1.5, -2.0};
    ADD(l, Py_BuildValue(""));
    ADD(l, Py_BuildValue("()"));
    ADD(l, Py_BuildValue("[]"));
    ADD(l, Py_BuildValue("{}"));
    ADD(l, Py_BuildValue("i", 5));
    ADD(l, Py_BuildValue("(i)", 5));
    ADD(l, Py_BuildValue("i, i: i\ti", 1, 2, 3, 4));
    ADD(l, Py_BuildValue("(bBhHiI)", -1, 255, -32768, 65535, -7, 4294967295u));
    ADD(l, Py_BuildValue("(lkLKn)", -1L, 18446744073709551615UL, (long long)-9223372036854775807LL - 1,
                         18446744073709551615ULL, (Py_ssize_t)-3));
    ADD(l, Py_BuildValue("(fdD)", 1.5f, -0.25, &z));
    ADD(l, Py_BuildValue("(cCCp)", 'x', 0x263a, 0x10ffff, 42));
    ADD(l, Py_BuildValue("C", 0x110000));
    ADD(l, Py_BuildValue("C", -1));
    ADD(l, Py_BuildValue("(ss#zz#Uy#y)", "text", "abcdef", (Py_ssize_t)3, (char *)NULL, "zz",
                         (Py_ssize_t)1, "u", "b\0c", (Py_ssize_t)3, "y"));
    ADD(l, Py_BuildValue("(sy)", (char *)NULL, (char *)NULL));
    ADD(l, Py_BuildValue("s#", "x", (Py_ssize_t)-1));
    ADD(l, Py_BuildValue("(uu#u)", L"wide", L"wider", (Py_ssize_t)3, (wchar_t *)NULL));
    ADD(l, Py_BuildValue("s", "\xff"));
    ADD(l, Py_BuildValue("y", "\xff"));
    ADD(l, Py_BuildValue("{s:i,s:[i,(i,i)],i:{}}", "a", 1, "b", 2, 3, 4, 5));
    ADD(l, Py_BuildValue("[i,[i,[i,[i]]]]", 1, 2, 3, 4));
    ADD(l, Py_BuildValue("((((i))))", 7));
    ADD(l, Py_BuildValue("O&", make_object, (void *)"converted"));
    ADD(l, Py_BuildValue("(iO&)", 1, fail_object, (void *)"conv"));
    ADD(l, Py_BuildValue("(O)", (PyObject *)NULL));
    ADD(l, Py_BuildValue("{i:i,i}", 1, 2, 3));
    ADD(l, Py_BuildValue("{O:i}", l, 1));
    ADD(l, Py_BuildValue("[i", 1));
    ADD(l, Py_BuildValue("(i]", 1));
    ADD(l, Py_BuildValue("w"));
    ADD(l, Py_BuildValue("(i)x", 1));
    ADD(l, Py_BuildValue(")"));
    ADD(l, va_build("(is)", 9, "va"));
    ADD(l, va_build(""));
    {
        PyObject *a = PyLong_FromLong(10);
        PyObject *b = PyUnicode_FromString("b");
        ADD(l, PyTuple_Pack(2, a, b));
        ADD(l, PyTuple_Pack(0));
        ADD(l, Py_BuildValue("(OS)", a, b));
        Py_DECREF(a);
        Py_DECREF(b);
    }
    return l;
}

static PyObject *
steal_on_error(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    /* N arguments after a failing unit are still consumed: the refcount returns to 1. */
    PyObject *owned = PyUnicode_FromString("owned-text");
    if (owned == NULL) {
        return NULL;
    }
    Py_INCREF(owned);
    Py_INCREF(owned);
    Py_INCREF(owned);
    PyObject *r1 = Py_BuildValue("(iO&N)", 1, fail_object, (void *)"x", owned);
    PyObject *r2 = Py_BuildValue("[O&N]", fail_object, (void *)"y", owned);
    PyObject *r3 = Py_BuildValue("{s:O&,s:N}", "a", fail_object, (void *)"z", "b", owned);
    int failed = r1 == NULL && r2 == NULL && r3 == NULL;
    PyErr_Clear();
    PyObject *result = Py_BuildValue("(in)", failed, Py_REFCNT(owned));
    Py_DECREF(owned);
    return result;
}

static PyObject *
calls(PyObject *self, PyObject *args)
{
    PyObject *func, *obj;
    if (!PyArg_ParseTuple(args, "OO", &func, &obj)) {
        return NULL;
    }
    PyObject *l = PyList_New(0);
    if (l == NULL) {
        return NULL;
    }
    PyObject *name = PyUnicode_FromString("method");
    PyObject *missing = PyUnicode_FromString("missing");
    PyObject *one = PyLong_FromLong(1);
    PyObject *pair = Py_BuildValue("(ii)", 7, 8);
    ADD(l, PyObject_CallFunction(func, NULL));
    ADD(l, PyObject_CallFunction(func, ""));
    ADD(l, PyObject_CallFunction(func, "i", 1));
    ADD(l, PyObject_CallFunction(func, "ii", 1, 2));
    ADD(l, PyObject_CallFunction(func, "(ii)", 1, 2));
    ADD(l, PyObject_CallFunction(func, "O", pair));
    ADD(l, PyObject_CallFunction(func, "(O)", pair));
    ADD(l, PyObject_CallFunction(func, "[ii]", 1, 2));
    ADD(l, PyObject_CallFunction(func, "x"));
    ADD(l, PyObject_CallFunction(NULL, "i", 1));
    ADD(l, PyObject_CallFunction(one, "i", 1));
    ADD(l, PyObject_CallMethod(obj, "method", "si", "a", 2));
    ADD(l, PyObject_CallMethod(obj, "method", NULL));
    ADD(l, PyObject_CallMethod(obj, "missing", NULL));
    ADD(l, PyObject_CallMethod(obj, "attr", NULL));
    ADD(l, PyObject_CallMethod(obj, NULL, NULL));
    ADD(l, PyObject_CallFunctionObjArgs(func, one, pair, NULL));
    ADD(l, PyObject_CallFunctionObjArgs(func, NULL));
    ADD(l, PyObject_CallMethodObjArgs(obj, name, one, NULL));
    ADD(l, PyObject_CallMethodObjArgs(obj, missing, NULL));
    ADD(l, PyObject_CallMethodObjArgs(obj, NULL, NULL));
    Py_DECREF(name);
    Py_DECREF(missing);
    Py_DECREF(one);
    Py_DECREF(pair);
    return l;
}

static PyMethodDef methods[] = {
    {"build_matrix", build_matrix, METH_NOARGS, NULL},
    {"steal_on_error", steal_on_error, METH_NOARGS, NULL},
    {"calls", calls, METH_VARARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "w8_build", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_w8_build(void)
{
    return PyModule_Create(&module);
}
