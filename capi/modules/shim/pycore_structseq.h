// x2 shim for CPython's internal pycore_structseq.h (ADR 0082).
#ifndef X2_SHIM_PYCORE_STRUCTSEQ_H
#define X2_SHIM_PYCORE_STRUCTSEQ_H

// PyStructSequence_NewType() with extra type flags (x2 honours
// Py_TPFLAGS_DISALLOW_INSTANTIATION).
PyAPI_FUNC(PyTypeObject *) _PyStructSequence_NewType(
    PyStructSequence_Desc *desc,
    unsigned long tp_flags);

#endif
