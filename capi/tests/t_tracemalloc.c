/* PyTraceMalloc_Track/Untrack: 0 while tracemalloc traces (the block shows up in the
   snapshot under its domain), -2 otherwise. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static PyObject *
track(PyObject *module, PyObject *args)
{
    unsigned int domain;
    Py_ssize_t address, size;
    if (!PyArg_ParseTuple(args, "Inn", &domain, &address, &size)) {
        return NULL;
    }
    return PyLong_FromLong(PyTraceMalloc_Track(domain, (uintptr_t)address, (size_t)size));
}

static PyObject *
untrack(PyObject *module, PyObject *args)
{
    unsigned int domain;
    Py_ssize_t address;
    if (!PyArg_ParseTuple(args, "In", &domain, &address)) {
        return NULL;
    }
    return PyLong_FromLong(PyTraceMalloc_Untrack(domain, (uintptr_t)address));
}

/* Allocate, resize or release a single raw block. */
static PyObject *
raw_block(PyObject *module, PyObject *args)
{
    static void *block;
    PyObject *size_arg;
    int zero = 0;
    if (!PyArg_ParseTuple(args, "O|p", &size_arg, &zero)) {
        return NULL;
    }
    size_t size = PyLong_AsSize_t(size_arg);
    if (size == (size_t)-1 && PyErr_Occurred()) {
        return NULL;
    }
    if (size == 0) {
        PyMem_RawFree(block);
        block = NULL;
        Py_RETURN_NONE;
    }
    void *next = block != NULL ? PyMem_RawRealloc(block, size) :
        zero ? PyMem_RawCalloc(size, 1) : PyMem_RawMalloc(size);
    if (next == NULL) {
        return PyErr_NoMemory();
    }
    block = next;
    Py_RETURN_NONE;
}

static PyMethodDef methods[] = {
    {"track", track, METH_VARARGS, NULL},
    {"untrack", untrack, METH_VARARGS, NULL},
    {"raw_block", raw_block, METH_VARARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_tracemalloc", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_t_tracemalloc(void)
{
    return PyModule_Create(&module_def);
}
