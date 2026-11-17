// x2 shim for CPython's internal pycore_critical_section.h (ADR 0082).
// Py_BEGIN_CRITICAL_SECTION() and friends are public (cpython/critical_section.h, included by
// Python.h); vendored modules use nothing else from this header but the lock assertion.
#ifndef X2_SHIM_PYCORE_CRITICAL_SECTION_H
#define X2_SHIM_PYCORE_CRITICAL_SECTION_H

// A no-op without free threading, as in CPython's default build.
#define _Py_CRITICAL_SECTION_ASSERT_OBJECT_LOCKED(op) ((void)(op))

#endif
