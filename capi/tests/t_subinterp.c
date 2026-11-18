/* The C API per interpreter (ADR 0113): a multi-phase module with module state, a heap type
   from PyType_FromModuleAndSpec and a static type, loaded in several interpreters. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

typedef struct {
    long count;
    PyObject *thing;
} State;

/* Process-wide counts of the state hooks (the library is loaded once). */
static long clears = 0;
static long frees = 0;

static PyObject *
thing_count(PyObject *self, PyObject *unused)
{
    State *state = PyType_GetModuleState(Py_TYPE(self));
    if (state == NULL) {
        return NULL;
    }
    return PyLong_FromLong(state->count);
}

static PyObject *
thing_module(PyObject *self, PyObject *unused)
{
    return Py_NewRef(PyType_GetModule(Py_TYPE(self)));
}

static PyMethodDef thing_methods[] = {
    {"count", thing_count, METH_NOARGS, NULL},
    {"module", thing_module, METH_NOARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static PyType_Slot thing_slots[] = {
    {Py_tp_methods, thing_methods},
    {0, NULL},
};

static PyType_Spec thing_spec = {
    .name = "t_subinterp.Thing",
    .basicsize = sizeof(PyObject),
    .flags = Py_TPFLAGS_DEFAULT,
    .slots = thing_slots,
};

static PyObject *
static_ping(PyObject *self, PyObject *unused)
{
    return PyUnicode_FromString("pong");
}

static PyMethodDef static_methods[] = {
    {"ping", static_ping, METH_NOARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static PyTypeObject Static_Type = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "t_subinterp.Static",
    .tp_basicsize = sizeof(PyObject),
    .tp_flags = Py_TPFLAGS_DEFAULT,
    .tp_methods = static_methods,
    .tp_new = PyType_GenericNew,
};

static PyObject *
bump(PyObject *module, PyObject *unused)
{
    State *state = PyModule_GetState(module);
    state->count++;
    return PyLong_FromLong(state->count);
}

static PyObject *
interp_id(PyObject *module, PyObject *unused)
{
    return PyLong_FromLongLong(PyInterpreterState_GetID(PyInterpreterState_Get()));
}

static PyObject *
is_main(PyObject *module, PyObject *unused)
{
    return PyBool_FromLong(PyInterpreterState_Get() == PyInterpreterState_Main());
}

static PyObject *
consistent(PyObject *module, PyObject *unused)
{
    PyInterpreterState *interp = PyInterpreterState_Get();
    int same = PyThreadState_GetInterpreter(PyThreadState_Get()) == interp;
    int listed = 0;
    PyInterpreterState *last = NULL;
    for (PyInterpreterState *each = PyInterpreterState_Head(); each != NULL;
         each = PyInterpreterState_Next(each)) {
        listed |= each == interp;
        last = each;
    }
    return Py_BuildValue("(iii)", same, listed, last == PyInterpreterState_Main());
}

static PyObject *
interp_dict(PyObject *module, PyObject *args)
{
    PyObject *key, *value;
    if (!PyArg_ParseTuple(args, "OO", &key, &value)) {
        return NULL;
    }
    PyObject *dict = PyInterpreterState_GetDict(PyInterpreterState_Get());
    if (dict == NULL) {
        return NULL;
    }
    return Py_XNewRef(PyDict_SetDefault(dict, key, value));
}

static PyObject *
value_error(PyObject *module, PyObject *unused)
{
    return Py_NewRef(PyExc_ValueError);
}

static PyObject *
float_type(PyObject *module, PyObject *unused)
{
    return Py_NewRef((PyObject *)&PyFloat_Type);
}

static PyObject *
long_ok(PyObject *module, PyObject *unused)
{
    PyObject *five = PyLong_FromLong(5);
    if (five == NULL) {
        return NULL;
    }
    int ok = Py_TYPE(five) == &PyLong_Type && PyLong_CheckExact(five)
             && PyObject_IsInstance(five, (PyObject *)&PyLong_Type) == 1;
    Py_DECREF(five);
    return PyBool_FromLong(ok);
}

static PyObject *
counts(PyObject *module, PyObject *unused)
{
    return Py_BuildValue("(ll)", clears, frees);
}

static PyMethodDef methods[] = {
    {"bump", bump, METH_NOARGS, NULL},
    {"interp_id", interp_id, METH_NOARGS, NULL},
    {"is_main", is_main, METH_NOARGS, NULL},
    {"consistent", consistent, METH_NOARGS, NULL},
    {"interp_dict", interp_dict, METH_VARARGS, NULL},
    {"value_error", value_error, METH_NOARGS, NULL},
    {"float_type", float_type, METH_NOARGS, NULL},
    {"long_ok", long_ok, METH_NOARGS, NULL},
    {"counts", counts, METH_NOARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static int
exec_module(PyObject *module)
{
    State *state = PyModule_GetState(module);
    state->count = 0;
    state->thing = PyType_FromModuleAndSpec(module, &thing_spec, NULL);
    if (state->thing == NULL || PyModule_AddObjectRef(module, "Thing", state->thing) < 0) {
        return -1;
    }
    if (PyType_Ready(&Static_Type) < 0) {
        return -1;
    }
    return PyModule_AddObjectRef(module, "Static", (PyObject *)&Static_Type);
}

static int
traverse(PyObject *module, visitproc visit, void *arg)
{
    State *state = PyModule_GetState(module);
    if (state != NULL) {
        Py_VISIT(state->thing);
    }
    return 0;
}

static int
clear(PyObject *module)
{
    State *state = PyModule_GetState(module);
    clears++;
    if (state != NULL) {
        Py_CLEAR(state->thing);
    }
    return 0;
}

static void
free_module(void *module)
{
    frees++;
}

static PyModuleDef_Slot slots[] = {
    {Py_mod_exec, exec_module},
    {Py_mod_multiple_interpreters, Py_MOD_PER_INTERPRETER_GIL_SUPPORTED},
    {0, NULL},
};

static struct PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT,
    .m_name = "t_subinterp",
    .m_size = sizeof(State),
    .m_methods = methods,
    .m_slots = slots,
    .m_traverse = traverse,
    .m_clear = clear,
    .m_free = free_module,
};

PyMODINIT_FUNC
PyInit_t_subinterp(void)
{
    return PyModuleDef_Init(&module_def);
}
