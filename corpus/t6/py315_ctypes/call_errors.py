# tier: 6
# features: py315, ctypes
# expect: stdout
# Errors from foreign calls, prototypes and libraries.
import ctypes

libc = ctypes.CDLL(None)
sqrt = libc.sqrt
sqrt.restype = ctypes.c_double
sqrt.argtypes = (ctypes.c_double,)
proto = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.c_int)
CMP = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.c_int, ctypes.c_int)
abs_ = libc.abs


def attempt(label, func):
    try:
        print(label, func())
    except Exception as exc:
        print(label, type(exc).__name__, exc)

attempt("argcount", lambda: sqrt())
attempt("argtype", lambda: sqrt("x"))
attempt("convert", lambda: libc.abs(object()))
attempt("overflow", lambda: libc.abs(2**70))
attempt("too many", lambda: proto(("abs", libc), ((1, "value"),))(1, 2))
attempt("required", lambda: proto(("abs", libc), ((1, "value"),))())
attempt("no argtypes", lambda: ctypes._CFuncPtr(lambda: 0))
attempt("not callable", lambda: CMP(42.0))
attempt("bad restype", lambda: setattr(abs_, "restype", 3))
attempt("bad errcheck", lambda: setattr(abs_, "errcheck", 3))
attempt("bad paramflags", lambda: proto(("abs", libc), (1,)))
attempt("paramflags len", lambda: proto(("abs", libc), ((1,), (1,))))
attempt("out not pointer", lambda: proto(("abs", libc), ((2,),)))
try:
    libc.no_such_function_xyz
except AttributeError as exc:
    print("missing AttributeError", "no_such_function_xyz" in str(exc))
try:
    ctypes.CDLL("/nonexistent/libnothing.so")
except OSError as exc:
    print("dlopen OSError", "libnothing" in str(exc))
