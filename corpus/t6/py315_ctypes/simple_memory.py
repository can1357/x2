# tier: 6
# features: py315, ctypes
# expect: stdout
# Simple types: byte order variants, buffers, from_buffer and resize.
import ctypes
import _ctypes

print(ctypes.c_int.__ctype_be__.__name__, ctypes.c_int.__ctype_le__ is ctypes.c_int)
print(ctypes.c_int.__ctype_be__(1).value, bytes(ctypes.c_int.__ctype_be__(1)))
print(_ctypes.buffer_info(ctypes.c_long), _ctypes.buffer_info(ctypes.c_int.__ctype_be__))
m = memoryview(ctypes.c_double(1.0))
print(m.format, m.itemsize, m.nbytes, m.shape, m.readonly)
print(bytes(ctypes.c_int(0x01020304)), ctypes.c_int.from_buffer_copy(b"\x01\x00\x00\x00").value)
buf = bytearray(8)
v = ctypes.c_int.from_buffer(buf, 4)
v.value = 0x7f
print(buf, v._b_needsfree_, ctypes.c_int(1)._b_needsfree_, v._b_base_, type(v._objects).__name__)
r = ctypes.c_int(3)
ctypes.resize(r, 16)
print(ctypes.sizeof(r), r.value, ctypes.sizeof(ctypes.c_int))
d = ctypes.c_double.__ctype_be__(1.5)
print(d.value, bytes(d).hex(), ctypes.c_float.__ctype_be__(2.0).value)
