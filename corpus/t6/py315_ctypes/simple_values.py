# tier: 6
# features: py315, ctypes
# expect: stdout
# Fundamental ctypes types: sizes, alignment, values, conversions and reprs.
import ctypes

names = ["c_bool", "c_char", "c_wchar", "c_byte", "c_ubyte", "c_short", "c_ushort", "c_int",
         "c_uint", "c_long", "c_ulong", "c_longlong", "c_ulonglong", "c_float", "c_double",
         "c_size_t", "c_ssize_t", "c_void_p", "c_char_p", "c_wchar_p",
         "c_int8", "c_uint16", "c_int32", "c_uint64", "py_object"]
for name in names:
    t = getattr(ctypes, name)
    print(name, t._type_, ctypes.sizeof(t), ctypes.alignment(t), type(t).__name__, t.__mro__[1].__name__)

ld = ctypes.c_longdouble
print(ld._type_ in "dg", ctypes.sizeof(ld) >= ctypes.sizeof(ctypes.c_double), ld(2.5).value)
print(ctypes.c_int(5), ctypes.c_int(5).value, ctypes.c_uint(-1).value, ctypes.c_ubyte(257).value)
print(ctypes.c_byte(200).value, ctypes.c_short(70000).value, ctypes.c_longlong(2**63).value)
print(ctypes.c_float(1.1).value, ctypes.c_double(2.5), ctypes.c_bool(3).value, ctypes.c_bool([]).value)
print(ctypes.c_char(b"x"), ctypes.c_char(65).value, ctypes.c_wchar("\u20ac").value)
print(ctypes.c_char_p(b"hello").value, ctypes.c_wchar_p("w\u00f6rld").value, ctypes.c_void_p(None).value)
print(ctypes.c_void_p(1234).value, ctypes.c_char_p().value, bool(ctypes.c_int()), bool(ctypes.c_int(1)))
print(ctypes.py_object([1, 2]).value, ctypes.c_double_complex(1 + 2j).value, ctypes.c_float_complex(3j).value)
x = ctypes.c_int(7)
x.value = 42
print(x.value, ctypes.c_int.from_param(3), ctypes.c_double.from_param(1.5), ctypes.c_char.from_param(b"q"))


class Sub(ctypes.c_int):
    pass


print(type(Sub(3).value).__name__, Sub.from_param(4), repr(Sub(5)).startswith("<Sub object at "))
