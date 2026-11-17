# tier: 6
# features: py315, ctypes
# expect: stdout
# Calls into the C library: argument and result conversion, variadic calls, structures.
import ctypes
import os

libc = ctypes.CDLL(None)
print(libc.strlen(b"hello"), libc.abs(-7), libc.labs(ctypes.c_long(-8)))
libc.strlen.argtypes = [ctypes.c_char_p]
libc.strlen.restype = ctypes.c_size_t
print(libc.strlen(b"argtypes"), libc.strlen.argtypes, libc.strlen.restype.__name__)
sqrt = libc.sqrt
sqrt.restype = ctypes.c_double
sqrt.argtypes = (ctypes.c_double,)
pow_ = libc["pow"]
pow_.restype = ctypes.c_double
print(sqrt(2.0), sqrt(16), pow_(ctypes.c_double(2), ctypes.c_double(10)), pow_.__name__)
os.environ["X2_CTYPES_PROBE"] = "found"
getenv = libc.getenv
getenv.restype = ctypes.c_char_p
getenv.argtypes = [ctypes.c_char_p]
print(getenv(b"X2_CTYPES_PROBE"), getenv(b"X2_CTYPES_MISSING"))
buf = ctypes.create_string_buffer(32)
snprintf = libc.snprintf
snprintf.argtypes = [ctypes.c_char_p, ctypes.c_size_t, ctypes.c_char_p]
snprintf.restype = ctypes.c_int
n = snprintf(buf, 32, b"%d-%s-%.2f", ctypes.c_int(42), b"xy", ctypes.c_double(3.14159))
print(n, buf.value)
src = (ctypes.c_ubyte * 4)(1, 2, 3, 4)
dst = (ctypes.c_ubyte * 4)()
memcpy = libc.memcpy
memcpy.restype = ctypes.c_void_p
memcpy.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t]
print(list(dst), memcpy(dst, src, 4) == ctypes.addressof(dst), list(dst))


class Div(ctypes.Structure):
    _fields_ = [("quot", ctypes.c_int), ("rem", ctypes.c_int)]


class LDiv(ctypes.Structure):
    _fields_ = [("quot", ctypes.c_long), ("rem", ctypes.c_long)]


libc.div.restype = Div
libc.div.argtypes = [ctypes.c_int, ctypes.c_int]
libc.ldiv.restype = LDiv
libc.ldiv.argtypes = [ctypes.c_long, ctypes.c_long]
d = libc.div(17, 5)
print(d.quot, d.rem, type(d).__name__, libc.ldiv(-23, 4).quot, libc.ldiv(-23, 4).rem)
strtol = libc.strtol
strtol.restype = ctypes.c_long
strtol.argtypes = [ctypes.c_char_p, ctypes.POINTER(ctypes.c_char_p), ctypes.c_int]
end = ctypes.c_char_p()
print(strtol(b"123abc", ctypes.byref(end), 10), end.value)
print(type(libc).__name__, ctypes.sizeof(ctypes.c_void_p), libc.abs.__name__)
