// x2 shim for CPython's internal pycore_pylifecycle.h (ADR 0082).
#ifndef X2_SHIM_PYCORE_PYLIFECYCLE_H
#define X2_SHIM_PYCORE_PYLIFECYCLE_H

#include <locale.h>

// setlocale(CATEGORY, "") (Python/pylifecycle.c on platforms other than Android).
static inline char *
_Py_SetLocaleFromEnv(int category)
{
    return setlocale(category, "");
}

#endif
