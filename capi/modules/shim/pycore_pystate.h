// x2 shim for CPython's internal pycore_pystate.h (ADR 0082).
#ifndef X2_SHIM_PYCORE_PYSTATE_H
#define X2_SHIM_PYCORE_PYSTATE_H

// The current thread state.
#define _PyThreadState_GET() PyThreadState_Get()

#endif
