/* PEP 793: a module exported as a slot array through PyModExport_<name>, with name, doc,
   methods, state size, an exec slot and the ABI info slot. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>

typedef struct {
    long value;
} export_state;

static int
exec_module(PyObject *module)
{
    export_state *state = PyModule_GetState(module);
    state->value = 7;
    return PyModule_AddStringConstant(module, "STYLE", "PyModExport");
}

static PyObject *
state_value(PyObject *module, PyObject *Py_UNUSED(ignored))
{
    export_state *state = PyModule_GetState(module);
    state->value *= 2;
    return PyLong_FromLong(state->value);
}

static PyMethodDef methods[] = {
    {"state_value", state_value, METH_NOARGS, NULL},
    {NULL}
};

PyABIInfo_VAR(abi_info);

static PySlot slots[] = {
    PySlot_DATA(Py_mod_abi, &abi_info),
    PySlot_DATA(Py_mod_name, "t_export"),
    PySlot_DATA(Py_mod_doc, "exported through PyModExport"),
    PySlot_STATIC_DATA(Py_mod_methods, methods),
    PySlot_SIZE(Py_mod_state_size, sizeof(export_state)),
    PySlot_FUNC(Py_mod_exec, exec_module),
    PySlot_END
};

PyMODEXPORT_FUNC
PyModExport_t_export(void)
{
    return slots;
}
