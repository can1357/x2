/* Single-phase initialisation: PyModule_Create with m_size = -1, global C state, the init
   function run once per process (later imports reuse the cached module), PyState_FindModule. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

static long init_calls = 0;
static struct PyModuleDef module_def;

static PyObject *
counters(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    PyObject *found = PyState_FindModule(&module_def);
    return Py_BuildValue("(li)", init_calls, found == module);
}

static PyMethodDef methods[] = {
    {"counters", counters, METH_NOARGS, NULL},
    {NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT,
    .m_name = "t_singlephase",
    .m_doc = "single-phase module",
    .m_size = -1,
    .m_methods = methods,
};

PyMODINIT_FUNC
PyInit_t_singlephase(void)
{
    init_calls++;
    PyObject *module = PyModule_Create(&module_def);
    if (module == NULL) {
        return NULL;
    }
    if (PyModule_AddIntConstant(module, "INIT_CALLS", init_calls) < 0) {
        Py_DECREF(module);
        return NULL;
    }
    return module;
}
