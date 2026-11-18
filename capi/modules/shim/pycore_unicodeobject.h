// x2 shim for CPython's internal pycore_unicodeobject.h (ADR 0082): the UTF-8 encoder with
// an error handler, through the public codec API.
#ifndef X2_SHIM_PYCORE_UNICODEOBJECT_H
#define X2_SHIM_PYCORE_UNICODEOBJECT_H

// UNICODE encoded to a new UTF-8 bytes object with the ERRORS handler (Objects/unicodeobject.c).
static inline PyObject *
_PyUnicode_AsUTF8String(PyObject *unicode, const char *errors)
{
    return PyUnicode_AsEncodedString(unicode, "utf-8", errors);
}

#endif
