/* Multi-phase initialisation (PEP 489) with per-module state: m_size, two Py_mod_exec slots run
   in order, Py_mod_create, state reached from module functions, m_traverse/m_clear, and a
   fresh module object (with fresh state) for every module created from the definition. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

typedef struct {
    long calls;
    PyObject *history;
} module_state;

static PyObject *
create(PyObject *spec, PyModuleDef *def)
{
    PyObject *name = PyObject_GetAttrString(spec, "name");
    if (name == NULL) {
        return NULL;
    }
    PyObject *module = PyModule_NewObject(name);
    Py_DECREF(name);
    if (module != NULL && PyModule_AddStringConstant(module, "created_by", "Py_mod_create") < 0) {
        Py_CLEAR(module);
    }
    return module;
}

static int
exec_first(PyObject *module)
{
    module_state *state = PyModule_GetState(module);
    state->calls = 0;
    state->history = PyList_New(0);
    if (state->history == NULL) {
        return -1;
    }
    PyObject *step = PyUnicode_FromString("exec_first");
    if (step == NULL || PyList_Append(state->history, step) < 0) {
        Py_XDECREF(step);
        return -1;
    }
    Py_DECREF(step);
    return PyModule_AddIntConstant(module, "ANSWER", 42);
}

static int
exec_second(PyObject *module)
{
    module_state *state = PyModule_GetState(module);
    PyObject *step = PyUnicode_FromString("exec_second");
    if (step == NULL || PyList_Append(state->history, step) < 0) {
        Py_XDECREF(step);
        return -1;
    }
    Py_DECREF(step);
    return PyModule_AddObjectRef(module, "history", state->history);
}

static PyObject *
bump(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    module_state *state = PyModule_GetState(module);
    state->calls++;
    return PyLong_FromLong(state->calls);
}

static PyObject *
def_name(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    PyModuleDef *def = PyModule_GetDef(module);
    return Py_BuildValue("(sn)", def->m_name, def->m_size);
}

static int
traverse(PyObject *module, visitproc visit, void *arg)
{
    module_state *state = PyModule_GetState(module);
    Py_VISIT(state->history);
    return 0;
}

static int
clear(PyObject *module)
{
    module_state *state = PyModule_GetState(module);
    Py_CLEAR(state->history);
    return 0;
}

static PyMethodDef methods[] = {
    {"bump", bump, METH_NOARGS, "count calls in this module's state"},
    {"def_name", def_name, METH_NOARGS, NULL},
    {NULL}
};

static PyModuleDef_Slot slots[] = {
    {Py_mod_create, create},
    {Py_mod_exec, exec_first},
    {Py_mod_exec, exec_second},
    {0, NULL}
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT,
    .m_name = "t_multiphase",
    .m_doc = "multi-phase module",
    .m_size = sizeof(module_state),
    .m_methods = methods,
    .m_slots = slots,
    .m_traverse = traverse,
    .m_clear = clear,
};

PyMODINIT_FUNC
PyInit_t_multiphase(void)
{
    return PyModuleDef_Init(&module_def);
}
