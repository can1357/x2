# tier: 6
# features: py315, ctypes
# expect: stdout
# Call protocols: errno swapping, parameter flags, errcheck, PYFUNCTYPE.
import ctypes

libc = ctypes.CDLL(None, use_errno=True)
ctypes.set_errno(0)
close = libc.close
close.argtypes = [ctypes.c_int]
print(close(-1), ctypes.get_errno() == 9, ctypes.set_errno(5), ctypes.get_errno())
proto = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.c_int)
labs = proto(("abs", libc), ((1, "value", -4),))
print(labs(), labs(-9), labs(value=-11))


def check(result, func, arguments):
    return ("checked", result, arguments)


abs_ = libc.abs
abs_.errcheck = check
print(abs_(-3))
abs_.errcheck = lambda result, func, arguments: arguments
print(abs_(-3))
OutProto = ctypes.CFUNCTYPE(ctypes.c_char_p, ctypes.c_char_p, ctypes.POINTER(ctypes.c_char_p), ctypes.c_int)
strtol = libc.strtol
strtol.restype = ctypes.c_long
OutLong = ctypes.CFUNCTYPE(ctypes.c_long, ctypes.c_char_p, ctypes.POINTER(ctypes.c_char_p), ctypes.c_int)
parse = OutLong(("strtol", libc), ((1, "text"), (2, "end"), (1, "base", 10)))
print(parse(b"77rest"), parse(text=b"0x1f", base=16), OutProto is not OutLong)
Py = ctypes.PYFUNCTYPE(ctypes.py_object, ctypes.py_object)
print(Py._flags_ == ctypes._FUNCFLAG_CDECL | ctypes._FUNCFLAG_PYTHONAPI, ctypes.cast(None, ctypes.c_void_p).value)
