# tier: 6
# features: py315, ctypes
# expect: stdout
# Simple types: conversion and argument errors.
import ctypes
import _ctypes


def attempt(label, func):
    try:
        print(label, func())
    except Exception as exc:
        print(label, type(exc).__name__, exc)

attempt("float->int", lambda: ctypes.c_int(1.5))
attempt("str->int", lambda: ctypes.c_int("x"))
attempt("str->double", lambda: ctypes.c_double("x"))
attempt("char range", lambda: ctypes.c_char(300))
attempt("char bytes", lambda: ctypes.c_char(b"ab"))
attempt("wchar", lambda: ctypes.c_wchar("ab"))
attempt("char_p", lambda: ctypes.c_char_p("text"))
attempt("void_p", lambda: ctypes.c_void_p("x"))
attempt("from_param", lambda: ctypes.c_int.from_param("x"))
attempt("abstract", lambda: _ctypes._SimpleCData())
attempt("no _type_", lambda: type("T", (_ctypes._SimpleCData,), {}))
attempt("bad _type_", lambda: type("T", (_ctypes._SimpleCData,), {"_type_": "y"}))
attempt("sizeof", lambda: ctypes.sizeof(1))
attempt("alignment", lambda: ctypes.alignment("x"))
attempt("byref", lambda: ctypes.byref(1))
attempt("addressof", lambda: ctypes.addressof(2))
attempt("from_buffer ro", lambda: ctypes.c_int.from_buffer(b"abcd"))
attempt("from_buffer small", lambda: ctypes.c_int.from_buffer(bytearray(2)))
attempt("from_buffer_copy strided", lambda: ctypes.c_int.from_buffer_copy(memoryview(b"12345678")[::2]))
attempt("from_buffer neg", lambda: ctypes.c_int.from_buffer(bytearray(8), -1))
attempt("unhashable", lambda: ctypes.c_int(1).__hash__())
attempt("resize small", lambda: ctypes.resize(ctypes.c_int(), 2))
attempt("delete value", lambda: delattr(ctypes.c_int(), "value"))
attempt("py_object NULL", lambda: ctypes.py_object().value)
