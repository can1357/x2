/* A version-specific binary (no Py_LIMITED_API) under a stable-ABI name: a PEP 793 export hook
   whose Py_mod_abi slot declares the version-specific ABI.  CPython loads it; x2 refuses it
   when it creates the module (ADR 0078). */

#include <Python.h>

PyABIInfo_VAR(abi_info);

static PySlot unstable_slots[] = {
    PySlot_STATIC_DATA(Py_mod_abi, &abi_info),
    PySlot_STATIC_DATA(Py_mod_name, "t_stable_unstable_export"),
    PySlot_END,
};

PyMODEXPORT_FUNC PyModExport_t_stable_unstable_export(void);

PyMODEXPORT_FUNC
PyModExport_t_stable_unstable_export(void)
{
    return unstable_slots;
}
