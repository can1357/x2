/* W7: exception objects from C. PyErr_SetFromErrno* (every non-Windows variant, errno 0 and
   a filename pair), PyErr_SetImportError(Subclass), PyErr_SyntaxLocation* on a pending
   SyntaxError and on other exceptions, PyErr_ProgramText(Object), PyErr_NewException(WithDoc)
   argument forms, PyException_Get/Set* accessors and the PyUnicode*Error_* accessors. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <errno.h>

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

/* The pending exception itself (cleared), or None. */
static PyObject *
take_pending(void)
{
    if (!PyErr_Occurred()) {
        Py_RETURN_NONE;
    }
    return PyErr_GetRaisedException();
}

static PyObject *
from_errno(PyObject *module, PyObject *args)
{
    int which, code;
    PyObject *type;
    if (!PyArg_ParseTuple(args, "iiO", &which, &code, &type)) {
        return NULL;
    }
    PyObject *name = PyUnicode_FromString("file.txt");
    PyObject *name2 = PyUnicode_FromString("other.txt");
    PyObject *r = NULL;
    errno = code;
    switch (which) {
    case 0:
        r = PyErr_SetFromErrno(type);
        break;
    case 1:
        r = PyErr_SetFromErrnoWithFilename(type, "caf\xc3\xa9.txt");
        break;
    case 2:
        r = PyErr_SetFromErrnoWithFilenameObject(type, name);
        break;
    case 3:
        r = PyErr_SetFromErrnoWithFilenameObjects(type, name, name2);
        break;
    case 4:
        r = PyErr_SetFromErrnoWithFilenameObjects(type, NULL, name2);
        break;
    case 5:
        r = PyErr_SetFromErrnoWithFilename(type, NULL);
        break;
    }
    Py_DECREF(name);
    Py_DECREF(name2);
    PyObject *exc = take_pending();
    if (exc == Py_None) {
        return Py_BuildValue("(iN)", r == NULL, exc);
    }
    PyObject *result = Py_BuildValue("(isNNNN)", r == NULL, Py_TYPE(exc)->tp_name,
                                     PyObject_GetAttrString(exc, "errno"),
                                     PyObject_GetAttrString(exc, "strerror"),
                                     PyObject_GetAttrString(exc, "filename"),
                                     PyObject_GetAttrString(exc, "filename2"));
    PyObject *args2 = PyException_GetArgs(exc);
    PyObject *full = Py_BuildValue("(NN)", result, args2);
    Py_DECREF(exc);
    return full;
}

static PyObject *
import_error(PyObject *module, PyObject *args)
{
    PyObject *sub, *msg, *name, *path;
    if (!PyArg_ParseTuple(args, "OOOO", &sub, &msg, &name, &path)) {
        return NULL;
    }
#define ARG(x) ((x) == Py_Ellipsis ? NULL : (x))
    PyObject *r;
    if (sub == Py_None) {
        r = PyErr_SetImportError(ARG(msg), ARG(name), ARG(path));
    }
    else {
        r = PyErr_SetImportErrorSubclass(ARG(sub), ARG(msg), ARG(name), ARG(path));
    }
    PyObject *exc = take_pending();
    if (exc == Py_None || !PyObject_HasAttrString(exc, "name_from")) {
        PyObject *d = exc == Py_None ? Py_NewRef(Py_None) : Py_BuildValue("(sO)", Py_TYPE(exc)->tp_name, exc);
        Py_DECREF(exc);
        return Py_BuildValue("(iN)", r == NULL, d);
    }
    PyObject *result = Py_BuildValue("(isNNNNN)", r == NULL, Py_TYPE(exc)->tp_name,
                                     PyObject_GetAttrString(exc, "msg"),
                                     PyObject_GetAttrString(exc, "name"),
                                     PyObject_GetAttrString(exc, "path"),
                                     PyObject_GetAttrString(exc, "name_from"),
                                     PyException_GetArgs(exc));
    Py_DECREF(exc);
    return result;
}

static PyObject *
syntax_location(PyObject *module, PyObject *args)
{
    int which;
    PyObject *pending;
    if (!PyArg_ParseTuple(args, "iO", &which, &pending)) {
        return NULL;
    }
    if (pending != Py_None) {
        PyErr_SetObject((PyObject *)Py_TYPE(pending), pending);
    }
    PyObject *fname = PyUnicode_FromString("obj.py");
    switch (which) {
    case 0:
        PyErr_SyntaxLocation("loc.py", 3);
        break;
    case 1:
        PyErr_SyntaxLocationEx("loc.py", 4, 7);
        break;
    case 2:
        PyErr_SyntaxLocationObject(fname, 5, 2);
        break;
    case 3:
        PyErr_RangedSyntaxLocationObject(fname, 6, 1, 8, 9);
        break;
    case 4:
        PyErr_SyntaxLocationEx(NULL, 1, 0);
        break;
    }
    Py_DECREF(fname);
    PyObject *exc = take_pending();
    if (exc == Py_None) {
        return exc;
    }
    PyObject *attrs = PyTuple_New(8);
    const char *names[] = {"msg", "filename", "lineno", "offset", "end_lineno", "end_offset",
                           "text", "print_file_and_line"};
    for (int i = 0; i < 8; i++) {
        PyObject *v = PyObject_GetAttrString(exc, names[i]);
        if (v == NULL) {
            PyErr_Clear();
            v = PyUnicode_FromString("<missing>");
        }
        PyTuple_SET_ITEM(attrs, i, v);
    }
    PyObject *result = Py_BuildValue("(sNN)", Py_TYPE(exc)->tp_name, PyException_GetArgs(exc), attrs);
    Py_DECREF(exc);
    return result;
}

static PyObject *
program_text(PyObject *module, PyObject *args)
{
    PyObject *filename;
    int lineno;
    if (!PyArg_ParseTuple(args, "Oi", &filename, &lineno)) {
        return NULL;
    }
    PyObject *a = PyErr_ProgramTextObject(filename, lineno);
    PyObject *pa = describe_pending();
    PyObject *b = NULL;
    if (PyUnicode_Check(filename)) {
        b = PyErr_ProgramText(PyUnicode_AsUTF8(filename), lineno);
    }
    PyObject *pb = describe_pending();
    return Py_BuildValue("(NNNN)", a ? a : Py_NewRef(Py_None), pa, b ? b : Py_NewRef(Py_None), pb);
}

static PyObject *
new_exception(PyObject *module, PyObject *args)
{
    const char *name;
    PyObject *doc, *base, *dict;
    if (!PyArg_ParseTuple(args, "sOOO", &name, &doc, &base, &dict)) {
        return NULL;
    }
    PyObject *cls;
    if (doc == Py_Ellipsis) {
        cls = PyErr_NewException(name, ARG(base), ARG(dict));
    }
    else {
        cls = PyErr_NewExceptionWithDoc(name, doc == Py_None ? NULL : PyUnicode_AsUTF8(doc),
                                        ARG(base), ARG(dict));
    }
    if (cls == NULL) {
        return describe_pending();
    }
    PyObject *result = Py_BuildValue("(sNNNNs)", ((PyTypeObject *)cls)->tp_name,
                                     PyObject_GetAttrString(cls, "__name__"),
                                     PyObject_GetAttrString(cls, "__module__"),
                                     PyObject_GetAttrString(cls, "__qualname__"),
                                     PyObject_GetAttrString(cls, "__doc__"),
                                     PyExceptionClass_Name(cls));
    PyObject *mro = PyObject_GetAttrString(cls, "__mro__");
    PyObject *full = Py_BuildValue("(NNN)", result, mro, cls);
    return full;
}

static PyObject *
accessors(PyObject *module, PyObject *exc)
{
    PyObject *args = PyException_GetArgs(exc);
    PyObject *cause = PyException_GetCause(exc);
    PyObject *context = PyException_GetContext(exc);
    PyObject *tb = PyException_GetTraceback(exc);
    PyObject *before = Py_BuildValue("(OOOs)", args ? args : Py_None, cause ? cause : Py_None,
                                     context ? context : Py_None, tb ? Py_TYPE(tb)->tp_name : "NULL");
    Py_XDECREF(args);
    Py_XDECREF(cause);
    Py_XDECREF(context);

    PyException_SetArgs(exc, Py_BuildValue("(si)", "new", 1));
    PyException_SetCause(exc, PyExc_TypeError == NULL ? NULL : PyObject_CallFunction(PyExc_TypeError, "s", "c"));
    PyException_SetContext(exc, PyObject_CallFunction(PyExc_KeyError, "s", "ctx"));
    int r1 = PyException_SetTraceback(exc, Py_None);
    PyObject *p1 = describe_pending();
    int r2 = PyException_SetTraceback(exc, Py_True);
    PyObject *p2 = describe_pending();
    int r3 = tb ? PyException_SetTraceback(exc, tb) : 9;
    Py_XDECREF(tb);
    PyObject *suppress = PyObject_GetAttrString(exc, "__suppress_context__");
    PyObject *after = Py_BuildValue("(NNNN)", PyException_GetArgs(exc), PyException_GetCause(exc),
                                    PyException_GetContext(exc), suppress);
    PyException_SetCause(exc, NULL);
    PyException_SetContext(exc, NULL);
    PyObject *cleared = Py_BuildValue("(NNN)", PyObject_GetAttrString(exc, "__cause__"),
                                      PyObject_GetAttrString(exc, "__context__"),
                                      PyObject_GetAttrString(exc, "__suppress_context__"));
    return Py_BuildValue("(NNiNiNiN)", before, after, r1, p1, r2, p2, r3, cleared);
}

static PyObject *
unicode_errors(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    PyObject *out = PyList_New(0);
    PyObject *dec = PyUnicodeDecodeError_Create("ascii", "ab\xff\xfe", 4, 2, 3, "ordinal not in range");
    Py_ssize_t s = -9, e = -9;
    PyUnicodeDecodeError_GetStart(dec, &s);
    PyUnicodeDecodeError_GetEnd(dec, &e);
    PyList_Append(out, Py_BuildValue("(ONNNnn)", dec, PyUnicodeDecodeError_GetEncoding(dec),
                                     PyUnicodeDecodeError_GetObject(dec),
                                     PyUnicodeDecodeError_GetReason(dec), s, e));
    PyUnicodeDecodeError_SetStart(dec, 10);
    PyUnicodeDecodeError_SetEnd(dec, 20);
    PyUnicodeDecodeError_GetStart(dec, &s);
    PyUnicodeDecodeError_GetEnd(dec, &e);
    PyUnicodeDecodeError_SetReason(dec, "r\xc3\xa9" "ason");
    PyList_Append(out, Py_BuildValue("(nnNO)", s, e, PyUnicodeDecodeError_GetReason(dec), dec));
    PyUnicodeDecodeError_SetStart(dec, -5);
    PyUnicodeDecodeError_SetEnd(dec, 0);
    PyUnicodeDecodeError_GetStart(dec, &s);
    PyUnicodeDecodeError_GetEnd(dec, &e);
    PyList_Append(out, Py_BuildValue("(nn)", s, e));

    PyObject *enc = PyObject_CallFunction(PyExc_UnicodeEncodeError, "sOnns", "latin-1",
                                          PyUnicode_FromString("x\xe2\x82\xac"), (Py_ssize_t)1,
                                          (Py_ssize_t)2, "nope");
    PyUnicodeEncodeError_GetStart(enc, &s);
    PyUnicodeEncodeError_GetEnd(enc, &e);
    PyList_Append(out, Py_BuildValue("(NNNnn)", PyUnicodeEncodeError_GetEncoding(enc),
                                     PyUnicodeEncodeError_GetObject(enc),
                                     PyUnicodeEncodeError_GetReason(enc), s, e));
    PyUnicodeEncodeError_SetStart(enc, 7);
    PyUnicodeEncodeError_SetEnd(enc, 9);
    PyUnicodeEncodeError_SetReason(enc, "other");
    PyUnicodeEncodeError_GetStart(enc, &s);
    PyUnicodeEncodeError_GetEnd(enc, &e);
    PyList_Append(out, Py_BuildValue("(nnO)", s, e, enc));

    PyObject *tr = PyObject_CallFunction(PyExc_UnicodeTranslateError, "Onns",
                                         PyUnicode_FromString("abc"), (Py_ssize_t)0,
                                         (Py_ssize_t)1, "tr");
    PyUnicodeTranslateError_GetStart(tr, &s);
    PyUnicodeTranslateError_GetEnd(tr, &e);
    PyList_Append(out, Py_BuildValue("(NNnn)", PyUnicodeTranslateError_GetObject(tr),
                                     PyUnicodeTranslateError_GetReason(tr), s, e));
    PyUnicodeTranslateError_SetStart(tr, 2);
    PyUnicodeTranslateError_SetEnd(tr, 3);
    PyUnicodeTranslateError_SetReason(tr, "x");
    PyList_Append(out, tr);

    /* Wrong object kinds. */
    PyObject *plain = PyObject_CallFunction(PyExc_ValueError, "s", "v");
    PyObject *r = PyUnicodeDecodeError_GetEncoding(plain);
    PyList_Append(out, Py_BuildValue("(iN)", r == NULL, describe_pending()));
    int ir = PyUnicodeEncodeError_GetStart(plain, &s);
    PyList_Append(out, Py_BuildValue("(iN)", ir, describe_pending()));
    r = PyUnicodeDecodeError_GetObject(enc);
    PyList_Append(out, Py_BuildValue("(iN)", r == NULL, describe_pending()));
    ir = PyUnicodeDecodeError_GetStart(enc, &s);
    PyList_Append(out, Py_BuildValue("(iN)", ir, describe_pending()));
    r = PyUnicodeEncodeError_GetEncoding(tr);
    PyList_Append(out, Py_BuildValue("(iN)", r == NULL, describe_pending()));

    PyObject *empty = PyUnicodeDecodeError_Create("utf-8", "", 0, 0, 0, "empty");
    PyUnicodeDecodeError_GetStart(empty, &s);
    PyUnicodeDecodeError_GetEnd(empty, &e);
    PyList_Append(out, Py_BuildValue("(nn)", s, e));
    PyObject *bad = PyUnicodeDecodeError_Create("utf-8", "abc", 3, 5, 1, "inverted");
    PyList_Append(out, Py_BuildValue("(ON)", bad ? bad : Py_None, describe_pending()));

    Py_XDECREF(bad);
    Py_DECREF(empty);
    Py_DECREF(plain);
    Py_DECREF(tr);
    Py_DECREF(enc);
    Py_DECREF(dec);
    return out;
}

static PyMethodDef methods[] = {
    {"from_errno", from_errno, METH_VARARGS, NULL},
    {"import_error", import_error, METH_VARARGS, NULL},
    {"syntax_location", syntax_location, METH_VARARGS, NULL},
    {"program_text", program_text, METH_VARARGS, NULL},
    {"new_exception", new_exception, METH_VARARGS, NULL},
    {"accessors", accessors, METH_O, NULL},
    {"unicode_errors", unicode_errors, METH_NOARGS, NULL},
    {NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "errors_objects", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_errors_objects(void)
{
    return PyModule_Create(&module_def);
}
