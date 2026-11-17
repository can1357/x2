/* W8: PyUnicode_FromFormat(V) for every conversion with flags, width and precision,
   PyBytes_FromFormat(V), PyOS_snprintf/PyOS_vsnprintf and the formatter behind PyErr_Format. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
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
unicode_matrix(PyObject *self, PyObject *args)
{
    PyObject *obj, *text, *type;
    if (!PyArg_ParseTuple(args, "OUO", &obj, &text, &type)) {
        return NULL;
    }
    PyObject *l = PyList_New(0);
    if (l == NULL) {
        return NULL;
    }
    ADD(l, PyUnicode_FromFormat("plain text"));
    ADD(l, PyUnicode_FromFormat(""));
    ADD(l, PyUnicode_FromFormat("100%%"));
    ADD(l, PyUnicode_FromFormat("[%d|%i|%u|%x|%X|%o]", -42, 42, 42u, 255u, 255u, 8u));
    ADD(l, PyUnicode_FromFormat("[%ld|%lu|%lx]", -42L, 42UL, 255UL));
    ADD(l, PyUnicode_FromFormat("[%lld|%llu|%llX]", (long long)INT64_MIN, (unsigned long long)UINT64_MAX,
                                (unsigned long long)UINT64_MAX));
    ADD(l, PyUnicode_FromFormat("[%zd|%zu|%zi|%zx]", (Py_ssize_t)-5, (size_t)5, (Py_ssize_t)7,
                                (size_t)255));
    ADD(l, PyUnicode_FromFormat("[%td|%jd|%ju]", (ptrdiff_t)-3, (intmax_t)-4, (uintmax_t)4));
    ADD(l, PyUnicode_FromFormat("[%5d|%-5d|%05d|%-05d|%.3d|%8.3d|%-8.3d|%08.3d]", 42, 42, 42, 42,
                                7, 7, 7, 7));
    ADD(l, PyUnicode_FromFormat("[%5d|%05d|%.4d|%6.4d]", -42, -42, -42, -42));
    ADD(l, PyUnicode_FromFormat("[%*d|%-*d|%*d|%.*d|%.*d]", 6, 1, 6, 2, -6, 3, 4, 5, -1, 6));
    ADD(l, PyUnicode_FromFormat("[%#x|%#o]", 255u, 8u));
    ADD(l, PyUnicode_FromFormat("[%d|%d]", INT32_MIN, INT32_MAX));
    ADD(l, PyUnicode_FromFormat("[%u]", UINT32_MAX));
    ADD(l, PyUnicode_FromFormat("[%c|%c|%c]", 'a', 0x263a, 0x10ffff));
    ADD(l, PyUnicode_FromFormat("[%c]", 0x110000));
    ADD(l, PyUnicode_FromFormat("[%c]", -1));
    ADD(l, PyUnicode_FromFormat("[%s|%.2s|%5s|%-5s|%5.1s|%.0s]", "abc", "abc", "abc", "abc", "abc",
                                "abc"));
    ADD(l, PyUnicode_FromFormat("[%s|%.3s|%.2s|%.4s]", "caf\xc3\xa9", "caf\xc3\xa9", "\xc3\xa9x",
                                "caf\xc3\xa9"));
    ADD(l, PyUnicode_FromFormat("[%s]", "bad\xff\xfeutf8"));
    ADD(l, PyUnicode_FromFormat("[%.*s|%.*s|%*s]", 2, "abcd", -1, "abcd", -5, "ab"));
    ADD(l, PyUnicode_FromFormat("[%ls|%.2ls|%5ls]", L"wide", L"wide", L"w"));
    ADD(l, PyUnicode_FromFormat("[%U|%5U|%-5U|%.2U|%5.2U|%.*U|%*U]", text, text, text, text, text, 1,
                                text, -6, text));
    ADD(l, PyUnicode_FromFormat("[%V|%V|%.2V|%lV]", text, "unused", (PyObject *)NULL, "fallback",
                                (PyObject *)NULL, "fallback", (PyObject *)NULL, L"wide"));
    ADD(l, PyUnicode_FromFormat("[%S|%R|%A]", obj, obj, obj));
    ADD(l, PyUnicode_FromFormat("[%8S|%-8R|%.3A]", obj, obj, obj));
    ADD(l, PyUnicode_FromFormat("[%T|%#T|%N|%#N]", obj, obj, type, type));
    ADD(l, PyUnicode_FromFormat("[%N]", obj));
    ADD(l, PyUnicode_FromFormat("[%p]", (void *)NULL));
    ADD(l, PyUnicode_FromFormat("[%k]", 1));
    ADD(l, PyUnicode_FromFormat("[%ls]", L"x"));
    ADD(l, PyUnicode_FromFormat("[%lc]", 1));
    ADD(l, PyUnicode_FromFormat("[%5c]", 'x'));
    ADD(l, PyUnicode_FromFormat("[%lS]", obj));
    ADD(l, PyUnicode_FromFormat("tail %"));
    ADD(l, PyUnicode_FromFormat("[%llx|%lo]", 255ULL, 8UL));
    ADD(l, PyUnicode_FromFormat("caf\xc3\xa9 %d", 1));
    ADD(l, PyUnicode_FromFormat("[%99999999999999999999d]", 1));
    ADD(l, PyUnicode_FromFormat("[%.99999999999999999999d]", 1));
    ADD(l, PyUnicode_FromFormat("[%-0#5d]", 3));
    ADD(l, PyUnicode_FromFormat("[%zz]"));
    return l;
}

static PyObject *
pointer_format(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    void *p = (void *)(uintptr_t)0xdeadbeef;
    PyObject *u = PyUnicode_FromFormat("%p", p);
    PyObject *b = PyBytes_FromFormat("%p", p);
    if (u == NULL || b == NULL) {
        Py_XDECREF(u);
        Py_XDECREF(b);
        return NULL;
    }
    PyObject *result = Py_BuildValue("(NN)", u, b);
    return result;
}

static PyObject *
bytes_matrix(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    PyObject *l = PyList_New(0);
    if (l == NULL) {
        return NULL;
    }
    ADD(l, PyBytes_FromFormat("plain"));
    ADD(l, PyBytes_FromFormat("[%c|%d|%ld|%zd|%u|%lu|%zu|%i|%x]", 'z', -1, -2L, (Py_ssize_t)-3, 4u,
                              5UL, (size_t)6, 7, 255));
    ADD(l, PyBytes_FromFormat("[%s|%.2s|%5s|%.0s]", "abc", "abc", "abc", "abc"));
    ADD(l, PyBytes_FromFormat("[%%|%5d|%-3d]", 1, 2));
    ADD(l, PyBytes_FromFormat("[%c]", 256));
    ADD(l, PyBytes_FromFormat("[%c]", -1));
    const char *weird = "before %k after %d";
    ADD(l, PyBytes_FromFormat(weird, 1));
    ADD(l, PyBytes_FromFormat("[%lx]", 1L));
    ADD(l, PyBytes_FromFormat("[%s]", "\xff\x00x"));
    ADD(l, PyBytes_FromFormat("[%p]", (void *)NULL));
    ADD(l, PyBytes_FromFormat(""));
    ADD(l, PyBytes_FromFormat("caf\xc3\xa9"));
    return l;
}

static PyObject *
snprintf_matrix(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    char buffer[8];
    PyObject *l = PyList_New(0);
    if (l == NULL) {
        return NULL;
    }
    int n = PyOS_snprintf(buffer, sizeof(buffer), "%s-%d", "abc", 12345);
    ADD(l, Py_BuildValue("(iy)", n, buffer));
    n = PyOS_snprintf(buffer, sizeof(buffer), "%.2f", 3.14159);
    ADD(l, Py_BuildValue("(iy)", n, buffer));
    n = PyOS_snprintf(buffer, 1, "%s", "x");
    ADD(l, Py_BuildValue("(iy)", n, buffer));
    n = PyOS_snprintf(buffer, sizeof(buffer), "%5s|%-3c|%x", "ab", 'q', 255);
    ADD(l, Py_BuildValue("(iy)", n, buffer));
    return l;
}

static PyObject *
err_format(PyObject *self, PyObject *args)
{
    PyObject *obj;
    if (!PyArg_ParseTuple(args, "O", &obj)) {
        return NULL;
    }
    return PyErr_Format(PyExc_ValueError, "bad %R (%s) %d%%", obj, "detail", 3);
}

static PyMethodDef methods[] = {
    {"unicode_matrix", unicode_matrix, METH_VARARGS, NULL},
    {"pointer_format", pointer_format, METH_NOARGS, NULL},
    {"bytes_matrix", bytes_matrix, METH_NOARGS, NULL},
    {"snprintf_matrix", snprintf_matrix, METH_NOARGS, NULL},
    {"err_format", err_format, METH_VARARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "w8_format", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_w8_format(void)
{
    return PyModule_Create(&module);
}
