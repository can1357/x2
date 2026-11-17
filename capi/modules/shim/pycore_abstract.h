// x2 shim for CPython's internal pycore_abstract.h (ADR 0082).
#ifndef X2_SHIM_PYCORE_ABSTRACT_H
#define X2_SHIM_PYCORE_ABSTRACT_H

// operator.index(item).
#define _PyNumber_Index(item) PyNumber_Index(item)

#endif
