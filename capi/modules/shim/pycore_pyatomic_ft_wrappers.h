// x2 shim for CPython's internal pycore_pyatomic_ft_wrappers.h (ADR 0082): x2 builds the
// modules for a GIL-enabled ABI, where the wrappers are plain accesses.
#ifndef X2_SHIM_PYCORE_PYATOMIC_FT_WRAPPERS_H
#define X2_SHIM_PYCORE_PYATOMIC_FT_WRAPPERS_H

#define FT_ATOMIC_LOAD_INT_RELAXED(value) value
#define FT_ATOMIC_STORE_INT_RELAXED(value, new_value) value = new_value

#endif
