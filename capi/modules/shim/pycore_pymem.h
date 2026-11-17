// x2 shim for CPython's internal pycore_pymem.h (ADR 0082).
#ifndef X2_SHIM_PYCORE_PYMEM_H
#define X2_SHIM_PYCORE_PYMEM_H

#include <string.h>

// A PyMem_Malloc() copy of STR, or NULL without an exception (Objects/obmalloc.c).
static inline char *
_PyMem_Strdup(const char *str)
{
    size_t size = strlen(str) + 1;
    char *copy = PyMem_Malloc(size);
    if (copy == NULL) {
        return NULL;
    }
    memcpy(copy, str, size);
    return copy;
}

#endif
