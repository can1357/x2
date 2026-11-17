# tier: 6
# features: py315, ctypes
# expect: stdout
# Arrays: item and slice access, nesting, character arrays and buffers.
import ctypes
import _ctypes

Arr = ctypes.c_int * 5
a = Arr(1, 2, 3)
print(Arr.__name__, len(a), a[0], a[-1], a[1:4], a[::2], list(a), ctypes.sizeof(Arr), Arr._length_, Arr._type_.__name__)
a[4] = 9
a[0:2] = [7, 8]
cached = ctypes.c_int * 5
print(list(a), cached is Arr, (ctypes.c_int * 2) * 3)
grid = ((ctypes.c_double * 3) * 2)()
grid[1][2] = 4.5
print(grid[1][2], _ctypes.buffer_info(type(grid)), memoryview(grid).shape, memoryview(grid).format)
s = (ctypes.c_char * 8)()
s.value = b"abc"
print(s.value, s.raw, s[1], s[0:2])
w = (ctypes.c_wchar * 5)("h", "\u00e9")
print(w.value, w[0:2], len(w))
cs = ctypes.create_string_buffer(b"hi", 6)
print(cs.raw, ctypes.sizeof(cs), ctypes.create_unicode_buffer("xy").value)
print(Arr.from_buffer_copy(bytes(range(20)))[1], list((ctypes.c_ubyte * 3)()))
