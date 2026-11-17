/* PyArg_ParseTuple / PyArg_ParseTupleAndKeywords / PyArg_UnpackTuple format units and
   Py_BuildValue format units, including their error messages. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <string.h>

static PyObject *
parse_ints(PyObject *self, PyObject *args)
{
    unsigned char b = 0, B = 0;
    short h = 0;
    unsigned short H = 0;
    int i = 0;
    unsigned int I = 0;
    long l = 0;
    unsigned long k = 0;
    long long L = 0;
    unsigned long long K = 0;
    Py_ssize_t n = 0;
    if (!PyArg_ParseTuple(args, "bBhHiIlkLKn:parse_ints", &b, &B, &h, &H, &i, &I, &l, &k, &L, &K,
                          &n)) {
        return NULL;
    }
    return Py_BuildValue("(iiiiiIlkLKn)", b, B, h, H, i, I, l, k, L, K, n);
}

static PyObject *
parse_floats(PyObject *self, PyObject *args)
{
    float f = 0;
    double d = 0;
    Py_complex D = {0, 0};
    if (!PyArg_ParseTuple(args, "fdD:parse_floats", &f, &d, &D)) {
        return NULL;
    }
    return Py_BuildValue("(ddD)", (double)f, d, &D);
}

static PyObject *
parse_chars(PyObject *self, PyObject *args)
{
    char c = 0;
    int C = 0;
    int p = -1;
    if (!PyArg_ParseTuple(args, "cCp:parse_chars", &c, &C, &p)) {
        return NULL;
    }
    return Py_BuildValue("(ciC)", c, p, C);
}

static PyObject *
parse_strings(PyObject *self, PyObject *args)
{
    const char *s = NULL, *z = NULL, *zs = NULL;
    Py_ssize_t zs_len = 0, s_len = 0, y_len = 0;
    const char *s2 = NULL, *y = NULL;
    if (!PyArg_ParseTuple(args, "szs#z#y#:parse_strings", &s, &z, &s2, &s_len, &zs, &zs_len, &y,
                          &y_len)) {
        return NULL;
    }
    return Py_BuildValue("(szs#z#y#)", s, z, s2, s_len, zs, zs_len, y, y_len);
}

static PyObject *
parse_objects(PyObject *self, PyObject *args)
{
    PyObject *o = NULL, *typed = NULL, *bytes = NULL, *text = NULL;
    if (!PyArg_ParseTuple(args, "OO!SU:parse_objects", &o, &PyList_Type, &typed, &bytes, &text)) {
        return NULL;
    }
    return Py_BuildValue("(OOOO)", o, typed, bytes, text);
}

static int
to_double_converter(PyObject *obj, void *out)
{
    double value = PyFloat_AsDouble(obj);
    if (value == -1.0 && PyErr_Occurred()) {
        return 0;
    }
    *(double *)out = value * 2;
    return 1;
}

static PyObject *
parse_converter(PyObject *self, PyObject *args)
{
    double value = 0;
    if (!PyArg_ParseTuple(args, "O&:parse_converter", to_double_converter, &value)) {
        return NULL;
    }
    return PyFloat_FromDouble(value);
}

static PyObject *
parse_buffer(PyObject *self, PyObject *args)
{
    Py_buffer view;
    if (!PyArg_ParseTuple(args, "y*:parse_buffer", &view)) {
        return NULL;
    }
    PyObject *result = Py_BuildValue("(ny#)", view.len, (const char *)view.buf, view.len);
    PyBuffer_Release(&view);
    return result;
}

static PyObject *
parse_writable(PyObject *self, PyObject *args)
{
    Py_buffer view;
    if (!PyArg_ParseTuple(args, "w*:parse_writable", &view)) {
        return NULL;
    }
    if (view.len > 0) {
        ((char *)view.buf)[0] = 'X';
    }
    Py_ssize_t len = view.len;
    PyBuffer_Release(&view);
    return PyLong_FromSsize_t(len);
}

static PyObject *
parse_encoded(PyObject *self, PyObject *args)
{
    char *buffer = NULL;
    Py_ssize_t length = 0;
    if (!PyArg_ParseTuple(args, "es#:parse_encoded", "latin-1", &buffer, &length)) {
        return NULL;
    }
    PyObject *result = PyBytes_FromStringAndSize(buffer, length);
    PyMem_Free(buffer);
    return result;
}

static PyObject *
parse_nested(PyObject *self, PyObject *args)
{
    int a = 0, b = 0, c = 0;
    const char *name = "default";
    if (!PyArg_ParseTuple(args, "(ii)|(i)s;custom message for nested", &a, &b, &c, &name)) {
        return NULL;
    }
    return Py_BuildValue("(iiis)", a, b, c, name);
}

static PyObject *
parse_keywords(PyObject *self, PyObject *args, PyObject *kwargs)
{
    static char *kwlist[] = {"", "pos", "opt", "kwonly", NULL};
    int positional_only = 0;
    const char *pos = NULL;
    double opt = 1.5;
    PyObject *kwonly = Py_None;
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "is|d$O:parse_keywords", kwlist,
                                     &positional_only, &pos, &opt, &kwonly)) {
        return NULL;
    }
    return Py_BuildValue("(isdO)", positional_only, pos, opt, kwonly);
}

static PyObject *
unpack(PyObject *self, PyObject *args)
{
    PyObject *a = NULL, *b = NULL, *c = Py_None;
    if (!PyArg_UnpackTuple(args, "unpack", 2, 3, &a, &b, &c)) {
        return NULL;
    }
    return PyTuple_Pack(3, b, a, c);
}

static PyObject *
build_all(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    PyObject *owned = PyUnicode_FromString("stolen");
    if (owned == NULL) {
        return NULL;
    }
    Py_complex z = {1.5, -2.0};
    return Py_BuildValue(
        "{s:i,s:l,s:n,s:d,s:s,s:z,s:y#,s:N,s:O,s:(ii),s:[i,i],s:c,s:C,s:K,s:L,s:D,s:()}",
        "i", -7, "l", 1234567890123L, "n", (Py_ssize_t)-1, "d", 0.25, "s", "text", "z", NULL,
        "y#", "a\0b", (Py_ssize_t)3, "N", owned, "O", Py_True, "tuple", 1, 2, "list", 3, 4,
        "c", 'q', "C", 0x263A, "K", 18446744073709551615ULL, "L", -9223372036854775807LL - 1,
        "D", &z, "empty");
}

static PyObject *
build_shapes(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    PyObject *single = Py_BuildValue("i", 5);
    PyObject *none = Py_BuildValue("");
    PyObject *tuple1 = Py_BuildValue("(i)", 5);
    PyObject *flat = Py_BuildValue("ii", 1, 2);
    PyObject *nested = Py_BuildValue("((s)[{}])", "x");
    if (!single || !none || !tuple1 || !flat || !nested) {
        Py_XDECREF(single);
        Py_XDECREF(none);
        Py_XDECREF(tuple1);
        Py_XDECREF(flat);
        Py_XDECREF(nested);
        return NULL;
    }
    return Py_BuildValue("(NNNNN)", single, none, tuple1, flat, nested);
}

static PyObject *
build_error(PyObject *self, PyObject *arg)
{
    long which = PyLong_AsLong(arg);
    if (which == -1 && PyErr_Occurred()) {
        return NULL;
    }
    switch (which) {
    case 0:
        return Py_BuildValue("s", "\xff\xfe");
    case 1:
        return Py_BuildValue("(O)", (PyObject *)NULL);
    default:
        return Py_BuildValue("{s:i", "unterminated", 1);
    }
}

static PyMethodDef methods[] = {
    {"parse_ints", parse_ints, METH_VARARGS, NULL},
    {"parse_floats", parse_floats, METH_VARARGS, NULL},
    {"parse_chars", parse_chars, METH_VARARGS, NULL},
    {"parse_strings", parse_strings, METH_VARARGS, NULL},
    {"parse_objects", parse_objects, METH_VARARGS, NULL},
    {"parse_converter", parse_converter, METH_VARARGS, NULL},
    {"parse_buffer", parse_buffer, METH_VARARGS, NULL},
    {"parse_writable", parse_writable, METH_VARARGS, NULL},
    {"parse_encoded", parse_encoded, METH_VARARGS, NULL},
    {"parse_nested", parse_nested, METH_VARARGS, NULL},
    {"parse_keywords", (PyCFunction)(void (*)(void))parse_keywords, METH_VARARGS | METH_KEYWORDS,
     NULL},
    {"unpack", unpack, METH_VARARGS, NULL},
    {"build_all", build_all, METH_NOARGS, NULL},
    {"build_shapes", build_shapes, METH_NOARGS, NULL},
    {"build_error", build_error, METH_O, NULL},
    {NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_args", NULL, 0, methods,
};

PyMODINIT_FUNC
PyInit_t_args(void)
{
    return PyModuleDef_Init(&module_def);
}
