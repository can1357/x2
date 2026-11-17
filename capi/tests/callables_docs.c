/* W5 callables: docstrings written into C definitions after the objects exist, as numpy's
   `add_docstring` does (m_ml->ml_doc, tp_doc + tp_dict['__doc__'], d_member->doc,
   d_getset->doc, d_method->ml_doc, else `__doc__` setattr), must show in `__doc__`. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stddef.h>
#include <string.h>

typedef struct {
    PyObject_HEAD
    int value;
} DocObject;

static PyObject *
doc_method(PyObject *self, PyObject *Py_UNUSED(ignored))
{
    return PyLong_FromLong(((DocObject *)self)->value);
}

static PyObject *
doc_get(PyObject *self, void *Py_UNUSED(closure))
{
    return PyLong_FromLong(((DocObject *)self)->value + 1);
}

static PyMethodDef doc_methods[] = {
    {"method", doc_method, METH_NOARGS, NULL},
    {"documented", doc_method, METH_NOARGS, "documented()\n--\n\nAlready documented."},
    {NULL, NULL, 0, NULL},
};

static PyMemberDef doc_members[] = {
    {"value", Py_T_INT, offsetof(DocObject, value), 0, NULL},
    {NULL, 0, 0, 0, NULL},
};

static PyGetSetDef doc_getsets[] = {
    {"plus_one", doc_get, NULL, NULL, NULL},
    {NULL, NULL, NULL, NULL, NULL},
};

static PyTypeObject Doc_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "callables_docs.Doc",
    .tp_basicsize = sizeof(DocObject),
    .tp_flags = Py_TPFLAGS_DEFAULT,
    .tp_methods = doc_methods,
    .tp_members = doc_members,
    .tp_getset = doc_getsets,
    .tp_new = PyType_GenericNew,
};

/* numpy's arr_add_docstring (numpy/_core/src/multiarray/compiled_base.c), abridged. */
static PyObject *
add_docstring(PyObject *Py_UNUSED(module), PyObject *args)
{
    PyObject *obj, *str;
    if (!PyArg_ParseTuple(args, "OO", &obj, &str)) {
        return NULL;
    }
    if (!PyUnicode_Check(str)) {
        PyErr_SetString(PyExc_TypeError, "argument docstring of add_docstring should be a str");
        return NULL;
    }
    const char *docstr = PyUnicode_AsUTF8(str);
    if (docstr == NULL) {
        return NULL;
    }
#define ADDDOC(doc, name)                                                           \
    if (!(doc)) {                                                                   \
        doc = docstr;                                                               \
        Py_INCREF(str);                                                             \
    }                                                                               \
    else if (strcmp(doc, docstr) != 0) {                                            \
        PyErr_Format(PyExc_RuntimeError, "%s method %s", name,                      \
                     "already has a different docstring");                          \
        return NULL;                                                                \
    }
    if (Py_TYPE(obj) == &PyCFunction_Type) {
        PyCFunctionObject *new = (PyCFunctionObject *)obj;
        ADDDOC(new->m_ml->ml_doc, new->m_ml->ml_name);
    }
    else if (PyObject_TypeCheck(obj, &PyType_Type)) {
        PyTypeObject *new = (PyTypeObject *)obj;
        ADDDOC(new->tp_doc, new->tp_name);
        if (new->tp_dict != NULL && PyDict_CheckExact(new->tp_dict) &&
                PyDict_GetItemString(new->tp_dict, "__doc__") == Py_None) {
            if (PyDict_SetItemString(new->tp_dict, "__doc__", str) < 0) {
                return NULL;
            }
        }
    }
    else if (Py_TYPE(obj) == &PyMemberDescr_Type) {
        PyMemberDescrObject *new = (PyMemberDescrObject *)obj;
        ADDDOC(new->d_member->doc, new->d_member->name);
    }
    else if (Py_TYPE(obj) == &PyGetSetDescr_Type) {
        PyGetSetDescrObject *new = (PyGetSetDescrObject *)obj;
        ADDDOC(new->d_getset->doc, new->d_getset->name);
    }
    else if (Py_TYPE(obj) == &PyMethodDescr_Type) {
        PyMethodDescrObject *new = (PyMethodDescrObject *)obj;
        ADDDOC(new->d_method->ml_doc, new->d_method->ml_name);
    }
    else {
        PyObject *doc_attr = PyObject_GetAttrString(obj, "__doc__");
        if (doc_attr != NULL && doc_attr != Py_None && PyUnicode_Compare(doc_attr, str) != 0) {
            Py_DECREF(doc_attr);
            if (PyErr_Occurred()) {
                return NULL;
            }
            PyErr_SetString(PyExc_RuntimeError, "object already has a different docstring");
            return NULL;
        }
        Py_XDECREF(doc_attr);
        if (PyObject_SetAttrString(obj, "__doc__", str) < 0) {
            PyErr_SetString(PyExc_TypeError, "Cannot set a docstring for that object");
            return NULL;
        }
        Py_RETURN_NONE;
    }
#undef ADDDOC
    Py_RETURN_NONE;
}

static PyObject *
plain(PyObject *Py_UNUSED(module), PyObject *Py_UNUSED(ignored))
{
    Py_RETURN_NONE;
}

static PyMethodDef docs_functions[] = {
    {"add_docstring", add_docstring, METH_VARARGS, NULL},
    {"plain", plain, METH_NOARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef docs_module = {
    PyModuleDef_HEAD_INIT, "callables_docs", NULL, -1, docs_functions,
};

PyMODINIT_FUNC
PyInit_callables_docs(void)
{
    if (PyType_Ready(&Doc_Type) < 0) {
        return NULL;
    }
    PyObject *module = PyModule_Create(&docs_module);
    if (module == NULL) {
        return NULL;
    }
    if (PyModule_AddObjectRef(module, "Doc", (PyObject *)&Doc_Type) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    return module;
}
