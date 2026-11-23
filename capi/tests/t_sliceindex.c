/* _PyEval_SliceIndex and _PyEval_SliceIndexNotNone (cpython/ceval.h; lxml calls the first):
   None leaves the index alone (or is refused), objects with __index__ are clamped to
   Py_ssize_t, anything else raises TypeError. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

/* index(v, not_none): (status, index) with the index preset to 12345. */
static PyObject *
slice_index(PyObject *module, PyObject *args)
{
    PyObject *v;
    int not_none = 0;
    if (!PyArg_ParseTuple(args, "O|p", &v, &not_none)) {
        return NULL;
    }
    Py_ssize_t index = 12345;
    int status = not_none ? _PyEval_SliceIndexNotNone(v, &index)
                          : _PyEval_SliceIndex(v, &index);
    if (status == 0) {
        if (!PyErr_Occurred()) {
            PyErr_SetString(PyExc_AssertionError, "0 without an exception");
        }
        return NULL;
    }
    if (PyErr_Occurred()) {
        return NULL;
    }
    return Py_BuildValue("(in)", status, index);
}

static PyMethodDef methods[] = {
    {"index", slice_index, METH_VARARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef moduledef = {
    PyModuleDef_HEAD_INIT, "t_sliceindex", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_t_sliceindex(void)
{
    return PyModule_Create(&moduledef);
}
