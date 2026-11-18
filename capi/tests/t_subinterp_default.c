/* A multi-phase module with no Py_mod_multiple_interpreters slot: refused in subinterpreters with their own GIL (ADR 0113). */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static int
exec_module(PyObject *module)
{
    return PyModule_AddIntConstant(module, "ANSWER", 42);
}

static PyModuleDef_Slot slots[] = {
    {Py_mod_exec, exec_module},
    {0, NULL},
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT,
    .m_name = "t_subinterp_default",
    .m_size = 0,
    .m_slots = slots,
};

PyMODINIT_FUNC
PyInit_t_subinterp_default(void)
{
    return PyModuleDef_Init(&module_def);
}
