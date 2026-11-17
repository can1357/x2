# tier: 6
# features: py315, ctypes
# expect: stdout
# Errors from structures, arrays and pointers.
import ctypes
import pickle


class Point(ctypes.Structure):
    _fields_ = [("x", ctypes.c_int), ("y", ctypes.c_int)]


a = (ctypes.c_int * 5)()
s = (ctypes.c_char * 8)()
ip = ctypes.pointer(ctypes.c_int(10))


def attempt(label, func):
    try:
        print(label, func())
    except Exception as exc:
        print(label, type(exc).__name__, exc)

attempt("too many", lambda: Point(1, 2, 3))
attempt("dup", lambda: Point(1, x=2))
attempt("type", lambda: Point("a"))
attempt("index", lambda: a[5])
attempt("del item", lambda: a.__delitem__(0))
attempt("slice size", lambda: a.__setitem__(slice(0, 2), [1]))
attempt("value long", lambda: setattr(s, "value", b"123456789"))
attempt("final", lambda: setattr(Point, "_fields_", []))
attempt("abstract struct", lambda: ctypes.Structure())
attempt("bad field", lambda: type(ctypes.Structure)("B", (ctypes.Structure,), {"_fields_": [("x", int)]}))
attempt("bad bits", lambda: type(ctypes.Structure)("B", (ctypes.Structure,), {"_fields_": [("x", ctypes.c_double, 3)]}))
attempt("null", lambda: ctypes.POINTER(ctypes.c_int)().contents)
attempt("pointer no type", lambda: ctypes._Pointer())
attempt("pickle pointer", lambda: pickle.dumps(ip))
attempt("cast", lambda: ctypes.cast(1, ctypes.c_int))
attempt("neg array", lambda: ctypes.c_int * -1)
attempt("array len", lambda: type(ctypes.Array)("A", (ctypes.Array,), {"_type_": ctypes.c_int}))
attempt("anonymous", lambda: type(ctypes.Structure)("B", (ctypes.Structure,), {"_anonymous_": ["q"], "_fields_": [("x", ctypes.c_int)]}))
attempt("contents type", lambda: setattr(ip, "contents", 3))
attempt("struct assign", lambda: setattr(Point(), "x", Point()))
