/* A single-phase module: refused in every isolated subinterpreter (ADR 0113). */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static PyObject *
hello(PyObject *module, PyObject *unused)
{
    return PyUnicode_FromString("hello");
}

static PyMethodDef methods[] = {
    {"hello", hello, METH_NOARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "t_subinterp_single", NULL, -1, methods,
};

PyMODINIT_FUNC
PyInit_t_subinterp_single(void)
{
    return PyModule_Create(&module_def);
}
