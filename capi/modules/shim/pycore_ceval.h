// x2 shim for CPython's internal pycore_ceval.h (ADR 0082).
#ifndef X2_SHIM_PYCORE_CEVAL_H
#define X2_SHIM_PYCORE_CEVAL_H

// The recursion guard of the C API.
#define _Py_EnterRecursiveCall(where) Py_EnterRecursiveCall(where)
#define _Py_LeaveRecursiveCall() Py_LeaveRecursiveCall()

#endif
