/* PySequence_GetItem/SetItem/DelItem with negative indexes: CPython adds the length once and
   passes the result to sq_item even when it is still negative (numpy's dtype[-3] relies on the
   IndexError of PySequence_GetItem(names, -3) for a 2-field dtype). */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static PyObject *
get(PyObject *module, PyObject *args)
{
    PyObject *seq;
    Py_ssize_t i;
    if (!PyArg_ParseTuple(args, "On", &seq, &i)) {
        return NULL;
    }
    return PySequence_GetItem(seq, i);
}

static PyObject *
set(PyObject *module, PyObject *args)
{
    PyObject *seq, *value;
    Py_ssize_t i;
    if (!PyArg_ParseTuple(args, "OnO", &seq, &i, &value)) {
        return NULL;
    }
    if (PySequence_SetItem(seq, i, value) < 0) {
        return NULL;
    }
    return Py_NewRef(seq);
}

static PyObject *
del(PyObject *module, PyObject *args)
{
    PyObject *seq;
    Py_ssize_t i;
    if (!PyArg_ParseTuple(args, "On", &seq, &i)) {
        return NULL;
    }
    if (PySequence_DelItem(seq, i) < 0) {
        return NULL;
    }
    return Py_NewRef(seq);
}

static PyMethodDef methods[] = {
    {"get", get, METH_VARARGS, NULL},
    {"set", set, METH_VARARGS, NULL},
    {"delete", del, METH_VARARGS, NULL},
    {NULL},
};

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "t_seqitem", NULL, 0, methods, NULL, NULL, NULL, NULL,
};

PyMODINIT_FUNC
PyInit_t_seqitem(void)
{
    return PyModule_Create(&module);
}
