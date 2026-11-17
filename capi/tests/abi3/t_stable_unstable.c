/* A version-specific binary (no Py_LIMITED_API) under a stable-ABI name: multi-phase
   initialization whose Py_mod_abi slot declares the version-specific ABI.  CPython loads it;
   x2 refuses it when it creates the module (ADR 0078), before any slot code runs. */

#include <Python.h>

PyABIInfo_VAR(abi_info);

static PyModuleDef_Slot unstable_slots[] = {
    {Py_mod_abi, &abi_info},
    {0, NULL},
};

static struct PyModuleDef unstable_module = {
    PyModuleDef_HEAD_INIT,
    .m_name = "t_stable_unstable",
    .m_slots = unstable_slots,
};

PyMODINIT_FUNC
PyInit_t_stable_unstable(void)
{
    return PyModuleDef_Init(&unstable_module);
}
