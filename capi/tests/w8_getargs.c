/* W8: every PyArg_* format unit over a matrix of inputs, the keyword parsers (classic, fast
   _PyArg_Parser, _PyArg_UnpackKeywords, PyArg_ParseArray*), the positional helpers, cleanup of
   buffers and converters on failure, and the exact error messages. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <string.h>

/* Private entry points CPython exports for Argument Clinic and Cython. */
PyAPI_FUNC(int) _PyArg_ParseStack(PyObject *const *, Py_ssize_t, const char *, ...);
PyAPI_FUNC(int) _PyArg_ParseStackAndKeywords(PyObject *const *, Py_ssize_t, PyObject *,
                                             struct _PyArg_Parser *, ...);
PyAPI_FUNC(PyObject *const *) _PyArg_UnpackKeywords(PyObject *const *, Py_ssize_t, PyObject *,
                                                    PyObject *, struct _PyArg_Parser *, int, int,
                                                    int, int, PyObject **);
PyAPI_FUNC(int) _PyArg_CheckPositional(const char *, Py_ssize_t, Py_ssize_t, Py_ssize_t);
PyAPI_FUNC(int) _PyArg_NoKeywords(const char *, PyObject *);
PyAPI_FUNC(int) _PyArg_NoPositional(const char *, PyObject *);
PyAPI_FUNC(void) _PyArg_BadArgument(const char *, const char *, const char *, PyObject *);

static PyObject *
one(const char *unit, PyObject *arg)
{
    PyObject *args = PyTuple_Pack(1, arg);
    if (args == NULL) {
        return NULL;
    }
    char fmt[32];
    PyOS_snprintf(fmt, sizeof(fmt), "%s:unit", unit);
    PyObject *result = NULL;
    union {
        unsigned char b;
        short h;
        unsigned short H;
        int i;
        unsigned int I;
        long l;
        unsigned long k;
        long long L;
        unsigned long long K;
        Py_ssize_t n;
        float f;
        double d;
        Py_complex D;
        char c;
        const char *s;
        PyObject *o;
    } out;
    memset(&out, 0x5a, sizeof(out));
    Py_ssize_t size = -7;
    if (strcmp(unit, "b") == 0 || strcmp(unit, "B") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.b)) result = PyLong_FromLong(out.b);
    } else if (strcmp(unit, "h") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.h)) result = PyLong_FromLong(out.h);
    } else if (strcmp(unit, "H") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.H)) result = PyLong_FromLong(out.H);
    } else if (strcmp(unit, "i") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.i)) result = PyLong_FromLong(out.i);
    } else if (strcmp(unit, "I") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.I)) result = PyLong_FromUnsignedLong(out.I);
    } else if (strcmp(unit, "l") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.l)) result = PyLong_FromLong(out.l);
    } else if (strcmp(unit, "k") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.k)) result = PyLong_FromUnsignedLong(out.k);
    } else if (strcmp(unit, "L") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.L)) result = PyLong_FromLongLong(out.L);
    } else if (strcmp(unit, "K") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.K)) result = PyLong_FromUnsignedLongLong(out.K);
    } else if (strcmp(unit, "n") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.n)) result = PyLong_FromSsize_t(out.n);
    } else if (strcmp(unit, "f") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.f)) result = PyFloat_FromDouble(out.f);
    } else if (strcmp(unit, "d") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.d)) result = PyFloat_FromDouble(out.d);
    } else if (strcmp(unit, "D") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.D)) result = PyComplex_FromCComplex(out.D);
    } else if (strcmp(unit, "c") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.c)) result = PyBytes_FromStringAndSize(&out.c, 1);
    } else if (strcmp(unit, "C") == 0 || strcmp(unit, "p") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.i)) result = PyLong_FromLong(out.i);
    } else if (strcmp(unit, "s") == 0 || strcmp(unit, "z") == 0 || strcmp(unit, "y") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.s)) {
            result = out.s ? PyBytes_FromString(out.s) : Py_NewRef(Py_None);
        }
    } else if (strcmp(unit, "s#") == 0 || strcmp(unit, "z#") == 0 || strcmp(unit, "y#") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.s, &size)) {
            result = out.s ? Py_BuildValue("(y#n)", out.s, size, size)
                           : Py_BuildValue("(On)", Py_None, size);
        }
    } else if (strcmp(unit, "s*") == 0 || strcmp(unit, "z*") == 0 || strcmp(unit, "y*") == 0
               || strcmp(unit, "w*") == 0) {
        Py_buffer view;
        if (PyArg_ParseTuple(args, fmt, &view)) {
            result = Py_BuildValue("(y#nnis)", view.buf ? (const char *)view.buf : "", view.len,
                                   view.len, view.itemsize, view.readonly,
                                   view.obj ? Py_TYPE(view.obj)->tp_name : "NULL");
            PyBuffer_Release(&view);
        }
    } else if (strcmp(unit, "S") == 0 || strcmp(unit, "Y") == 0 || strcmp(unit, "U") == 0
               || strcmp(unit, "O") == 0) {
        if (PyArg_ParseTuple(args, fmt, &out.o)) result = Py_NewRef(out.o);
    } else if (strcmp(unit, "es") == 0 || strcmp(unit, "et") == 0) {
        char *buffer = NULL;
        if (PyArg_ParseTuple(args, fmt, "latin-1", &buffer)) {
            result = PyBytes_FromString(buffer);
            PyMem_Free(buffer);
        }
    } else if (strcmp(unit, "es#") == 0 || strcmp(unit, "et#") == 0) {
        char *buffer = NULL;
        if (PyArg_ParseTuple(args, fmt, NULL, &buffer, &size)) {
            result = PyBytes_FromStringAndSize(buffer, size);
            PyMem_Free(buffer);
        }
    } else {
        PyErr_SetString(PyExc_ValueError, "unknown unit");
    }
    Py_DECREF(args);
    return result;
}

static PyObject *
unit(PyObject *self, PyObject *args)
{
    const char *code;
    PyObject *arg;
    if (!PyArg_ParseTuple(args, "sO", &code, &arg)) {
        return NULL;
    }
    return one(code, arg);
}

static PyObject *
fixed_es(PyObject *self, PyObject *args)
{
    char storage[6] = "xxxxx";
    char *buffer = storage;
    Py_ssize_t size = sizeof(storage);
    if (!PyArg_ParseTuple(args, "et#:fixed_es", "utf-8", &buffer, &size)) {
        return NULL;
    }
    return Py_BuildValue("(y#ni)", buffer, size, size, buffer == storage);
}

static PyObject *
tuples(PyObject *self, PyObject *args)
{
    int a = -1, b = -1, c = -1;
    PyObject *o = NULL;
    if (!PyArg_ParseTuple(args, "(i(iO))|i:tuples", &a, &b, &o, &c)) {
        return NULL;
    }
    return Py_BuildValue("(iiOi)", a, b, o, c);
}

static PyObject *
tuple_strings(PyObject *self, PyObject *args)
{
    const char *s = NULL;
    int i = 0;
    if (!PyArg_ParseTuple(args, "(si)", &s, &i)) {
        return NULL;
    }
    return Py_BuildValue("(si)", s, i);
}

static PyObject *
messages(PyObject *self, PyObject *args)
{
    int which, a = 0, b = 0;
    PyObject *rest;
    if (!PyArg_ParseTuple(args, "iO", &which, &rest)) {
        return NULL;
    }
    int ok = 0;
    switch (which) {
    case 0: ok = PyArg_ParseTuple(rest, "ii", &a, &b); break;
    case 1: ok = PyArg_ParseTuple(rest, "ii:named", &a, &b); break;
    case 2: ok = PyArg_ParseTuple(rest, "ii;custom text", &a, &b); break;
    case 3: ok = PyArg_ParseTuple(rest, "i|i:opt", &a, &b); break;
    case 4: ok = PyArg_ParseTuple(rest, ":none"); break;
    case 5: ok = PyArg_ParseTuple(rest, "i", &a); break;
    case 6: ok = PyArg_ParseTuple(rest, "i!", &a); break;
    case 7: ok = PyArg_ParseTuple(rest, "w", &a); break;
    case 8: ok = PyArg_ParseTuple(rest, "x", &a); break;
    case 9: ok = PyArg_ParseTuple(rest, "ex", "utf-8", &a); break;
    case 10: ok = PyArg_ParseTuple(rest, "es", "utf-8", NULL); break;
    case 11: ok = PyArg_ParseTuple(rest, "es#", "utf-8", &a, NULL); break;
    }
    if (!ok) {
        return NULL;
    }
    return Py_BuildValue("(ii)", a, b);
}

static int converter_calls = 0;

static int
cleanup_converter(PyObject *obj, void *out)
{
    converter_calls++;
    if (obj == NULL) {
        /* cleanup call after a later failure */
        *(PyObject **)out = NULL;
        converter_calls += 100;
        return 0;
    }
    *(PyObject **)out = Py_NewRef(obj);
    return Py_CLEANUP_SUPPORTED;
}

static int
failing_converter(PyObject *obj, void *out)
{
    PyErr_Format(PyExc_ValueError, "converter rejected %R", obj);
    return 0;
}

static int
silent_converter(PyObject *obj, void *out)
{
    return 0;
}

static PyObject *
converters(PyObject *self, PyObject *args)
{
    int which;
    PyObject *rest;
    if (!PyArg_ParseTuple(args, "iO", &which, &rest)) {
        return NULL;
    }
    PyObject *held = NULL;
    int number = 0;
    Py_buffer view;
    converter_calls = 0;
    int ok = 0;
    switch (which) {
    case 0: ok = PyArg_ParseTuple(rest, "O&i:conv", cleanup_converter, &held, &number); break;
    case 1: ok = PyArg_ParseTuple(rest, "O&:conv", failing_converter, &held); break;
    case 2: ok = PyArg_ParseTuple(rest, "O&:conv", silent_converter, &held); break;
    case 3: ok = PyArg_ParseTuple(rest, "y*i:conv", &view, &number); break;
    }
    if (!ok) {
        PyObject *exc = PyErr_GetRaisedException();
        PyObject *result = Py_BuildValue("(iO)", converter_calls, exc);
        Py_DECREF(exc);
        return result;
    }
    PyObject *result = Py_BuildValue("(iOi)", converter_calls, held ? held : Py_None, number);
    Py_XDECREF(held);
    if (which == 3) {
        PyBuffer_Release(&view);
    }
    return result;
}

static PyObject *
object_type(PyObject *self, PyObject *args)
{
    PyObject *o = NULL;
    if (!PyArg_ParseTuple(args, "O!:object_type", &PyLong_Type, &o)) {
        return NULL;
    }
    return Py_NewRef(o);
}

static PyObject *
keywords(PyObject *self, PyObject *args, PyObject *kwargs)
{
    static char *kwlist[] = {"", "a", "b", "c", NULL};
    int p = -1, a = -1, b = -1;
    PyObject *c = NULL;
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "i|ii$O:keywords", kwlist, &p, &a, &b, &c)) {
        return NULL;
    }
    return Py_BuildValue("(iiiO)", p, a, b, c ? c : Py_None);
}

static PyObject *
keywords_required(PyObject *self, PyObject *args, PyObject *kwargs)
{
    static char *kwlist[] = {"alpha", "beta", NULL};
    int a = -1;
    const char *b = NULL;
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "is", kwlist, &a, &b)) {
        return NULL;
    }
    return Py_BuildValue("(is)", a, b);
}

static PyObject *
keywords_bad(PyObject *self, PyObject *args)
{
    int which;
    if (!PyArg_ParseTuple(args, "i", &which)) {
        return NULL;
    }
    PyObject *empty = PyTuple_New(0);
    PyObject *one_arg = Py_BuildValue("(i)", 1);
    int a = 0, b = 0;
    int ok = 0;
    static char *kw2[] = {"a", "b", NULL};
    static char *kw_empty[] = {"a", "", NULL};
    static char *kw1[] = {"a", NULL};
    switch (which) {
    case 0: ok = PyArg_ParseTupleAndKeywords(empty, NULL, "i|i|i", kw2, &a, &b); break;
    case 1: ok = PyArg_ParseTupleAndKeywords(empty, NULL, "$i|i", kw2, &a, &b); break;
    case 2: ok = PyArg_ParseTupleAndKeywords(empty, NULL, "i$i$i", kw2, &a, &b); break;
    case 3: ok = PyArg_ParseTupleAndKeywords(one_arg, NULL, "ii", kw_empty, &a, &b); break;
    case 4: ok = PyArg_ParseTupleAndKeywords(one_arg, NULL, "i", kw2, &a, &b); break;
    case 5: ok = PyArg_ParseTupleAndKeywords(one_arg, NULL, "ii", kw1, &a, &b); break;
    case 6: ok = PyArg_ParseTupleAndKeywords(NULL, NULL, "i", kw1, &a); break;
    case 7: ok = PyArg_ValidateKeywordArguments(empty); break;
    }
    Py_DECREF(empty);
    Py_DECREF(one_arg);
    if (!ok) {
        return NULL;
    }
    return Py_BuildValue("(ii)", a, b);
}

static PyObject *
validate(PyObject *self, PyObject *arg)
{
    if (!PyArg_ValidateKeywordArguments(arg)) {
        return NULL;
    }
    Py_RETURN_TRUE;
}

static const char *const fast_keywords[] = {"", "x", "y", "z", NULL};
static struct _PyArg_Parser fast_parser = {
    .format = "O|Oi$O:fast",
    .keywords = fast_keywords,
};

static PyObject *
fast(PyObject *self, PyObject *args, PyObject *kwargs)
{
    PyObject *p = NULL, *x = NULL, *z = NULL;
    int y = -1;
    if (!_PyArg_ParseTupleAndKeywordsFast(args, kwargs, &fast_parser, &p, &x, &y, &z)) {
        return NULL;
    }
    return Py_BuildValue("(OOiO)", p, x ? x : Py_None, y, z ? z : Py_None);
}

static PyObject *
fast_stack(PyObject *self, PyObject *const *args, Py_ssize_t nargs, PyObject *kwnames)
{
    PyObject *p = NULL, *x = NULL, *z = NULL;
    int y = -1;
    if (!_PyArg_ParseStackAndKeywords(args, nargs, kwnames, &fast_parser, &p, &x, &y, &z)) {
        return NULL;
    }
    return Py_BuildValue("(OOiO)", p, x ? x : Py_None, y, z ? z : Py_None);
}

static const char *const unpack_keywords[] = {"a", "b", "c", "d", NULL};
static struct _PyArg_Parser unpack_parser = {
    .keywords = unpack_keywords,
    .fname = "unpacked",
};

static PyObject *
unpack_kw(PyObject *self, PyObject *const *args, Py_ssize_t nargs, PyObject *kwnames)
{
    PyObject *buf[4] = {NULL, NULL, NULL, NULL};
    /* a required, b optional positional, c required keyword-only, d optional keyword-only */
    PyObject *const *out = _PyArg_UnpackKeywords(args, nargs, NULL, kwnames, &unpack_parser, 1,
                                                 2, 1, 0, buf);
    if (out == NULL) {
        return NULL;
    }
    PyObject *list = PyList_New(0);
    for (Py_ssize_t i = 0; i < 4 && list; i++) {
        PyObject *item = NULL;
        if (out == buf) {
            item = buf[i];
        }
        else if (i < nargs) {
            item = out[i];
        }
        if (PyList_Append(list, item ? item : Py_None) < 0) {
            Py_CLEAR(list);
        }
    }
    return list;
}

static PyObject *
stack_parse(PyObject *self, PyObject *const *args, Py_ssize_t nargs)
{
    int a = -1;
    const char *s = "none";
    if (!_PyArg_ParseStack(args, nargs, "i|s:stack_parse", &a, &s)) {
        return NULL;
    }
    return Py_BuildValue("(is)", a, s);
}

static PyObject *
array_parse(PyObject *self, PyObject *const *args, Py_ssize_t nargs, PyObject *kwnames)
{
    static const char *const kwlist[] = {"a", "b", NULL};
    int a = -1;
    double b = -1;
    if (kwnames == NULL) {
        if (!PyArg_ParseArray(args, nargs, "i|d:array_parse", &a, &b)) {
            return NULL;
        }
    } else if (!PyArg_ParseArrayAndKeywords(args, nargs, kwnames, "i|d:array_parse", kwlist, &a,
                                            &b)) {
        return NULL;
    }
    return Py_BuildValue("(id)", a, b);
}

static PyObject *
positional(PyObject *self, PyObject *args)
{
    int which;
    Py_ssize_t n;
    if (!PyArg_ParseTuple(args, "in", &which, &n)) {
        return NULL;
    }
    int ok = 1;
    switch (which) {
    case 0: ok = _PyArg_CheckPositional("checked", n, 1, 3); break;
    case 1: ok = _PyArg_CheckPositional(NULL, n, 2, 2); break;
    case 2: ok = _PyArg_CheckPositional("one", n, 1, 1); break;
    case 3: {
        PyObject *d = Py_BuildValue("{si}", "k", 1);
        PyObject *e = PyDict_New();
        ok = _PyArg_NoKeywords("nokw", n ? d : e);
        Py_DECREF(d);
        Py_DECREF(e);
        break;
    }
    case 4: {
        PyObject *t = n ? Py_BuildValue("(i)", 1) : PyTuple_New(0);
        ok = _PyArg_NoPositional("nopos", t);
        Py_DECREF(t);
        break;
    }
    case 5:
        _PyArg_BadArgument("badarg", "argument 'x'", "int", n ? Py_None : (PyObject *)&PyLong_Type);
        ok = 0;
        break;
    }
    if (!ok) {
        return NULL;
    }
    Py_RETURN_TRUE;
}

static PyObject *
compat(PyObject *self, PyObject *arg)
{
    int value = -1;
    if (!PyArg_Parse(arg, "i:compat", &value)) {
        return NULL;
    }
    return PyLong_FromLong(value);
}

static PyObject *
compat_bad(PyObject *self, PyObject *arg)
{
    int a = 0, b = 0;
    if (!PyArg_Parse(arg, "ii:compat_bad", &a, &b)) {
        return NULL;
    }
    Py_RETURN_NONE;
}

static PyObject *
unpack_tuple(PyObject *self, PyObject *args)
{
    PyObject *a = NULL, *b = NULL;
    if (!PyArg_UnpackTuple(args, "unpack_tuple", 0, 2, &a, &b)) {
        return NULL;
    }
    return Py_BuildValue("(OO)", a ? a : Py_None, b ? b : Py_None);
}

static PyObject *
unpack_not_tuple(PyObject *self, PyObject *arg)
{
    PyObject *a = NULL;
    if (!PyArg_UnpackTuple(arg, NULL, 1, 1, &a)) {
        return NULL;
    }
    return Py_NewRef(a);
}

static int
va_parse_helper(PyObject *args, const char *format, ...)
{
    va_list va;
    va_start(va, format);
    int ok = PyArg_VaParse(args, format, va);
    va_end(va);
    return ok;
}

static int
va_parse_kw_helper(PyObject *args, PyObject *kwargs, const char *format, char **kwlist, ...)
{
    va_list va;
    va_start(va, kwlist);
    int ok = PyArg_VaParseTupleAndKeywords(args, kwargs, format, kwlist, va);
    va_end(va);
    return ok;
}

static PyObject *
va_parse(PyObject *self, PyObject *args, PyObject *kwargs)
{
    static char *kwlist[] = {"a", "b", NULL};
    int a = -1;
    const char *b = "-";
    if (kwargs == NULL) {
        if (!va_parse_helper(args, "i|s:va_parse", &a, &b)) {
            return NULL;
        }
    } else if (!va_parse_kw_helper(args, kwargs, "i|s:va_parse", kwlist, &a, &b)) {
        return NULL;
    }
    return Py_BuildValue("(is)", a, b);
}

static PyMethodDef methods[] = {
    {"unit", unit, METH_VARARGS, NULL},
    {"fixed_es", fixed_es, METH_VARARGS, NULL},
    {"tuples", tuples, METH_VARARGS, NULL},
    {"tuple_strings", tuple_strings, METH_VARARGS, NULL},
    {"messages", messages, METH_VARARGS, NULL},
    {"converters", converters, METH_VARARGS, NULL},
    {"object_type", object_type, METH_VARARGS, NULL},
    {"keywords", (PyCFunction)(void (*)(void))keywords, METH_VARARGS | METH_KEYWORDS, NULL},
    {"keywords_required", (PyCFunction)(void (*)(void))keywords_required,
     METH_VARARGS | METH_KEYWORDS, NULL},
    {"keywords_bad", keywords_bad, METH_VARARGS, NULL},
    {"validate", validate, METH_O, NULL},
    {"fast", (PyCFunction)(void (*)(void))fast, METH_VARARGS | METH_KEYWORDS, NULL},
    {"fast_stack", (PyCFunction)(void (*)(void))fast_stack, METH_FASTCALL | METH_KEYWORDS, NULL},
    {"unpack_kw", (PyCFunction)(void (*)(void))unpack_kw, METH_FASTCALL | METH_KEYWORDS, NULL},
    {"stack_parse", (PyCFunction)(void (*)(void))stack_parse, METH_FASTCALL, NULL},
    {"array_parse", (PyCFunction)(void (*)(void))array_parse, METH_FASTCALL | METH_KEYWORDS,
     NULL},
    {"positional", positional, METH_VARARGS, NULL},
    {"compat", compat, METH_O, NULL},
    {"compat_bad", compat_bad, METH_O, NULL},
    {"unpack_tuple", unpack_tuple, METH_VARARGS, NULL},
    {"unpack_not_tuple", unpack_not_tuple, METH_O, NULL},
    {"va_parse", (PyCFunction)(void (*)(void))va_parse, METH_VARARGS | METH_KEYWORDS, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "w8_getargs", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_w8_getargs(void)
{
    return PyModule_Create(&module);
}
