# tier: 6
# features: ctypes, buffer, cpython_suite
# expect: stdout
# A ctypes object's buffer export spans its whole memory block (view->len = b_size), so
# after ctypes.resize() a memoryview sees the grown block (test_io's byteslike helper).
import ctypes


class Empty(ctypes.Structure):
    pass


obj = Empty()
ctypes.resize(obj, 5)
m = memoryview(obj)
print(ctypes.sizeof(obj), m.nbytes, m.format, m.shape, m.itemsize, m.ndim)
mb = m.cast("B")
print(mb.nbytes, mb.shape)
mb[:] = b"abcde"
print(bytes(mb), ctypes.string_at(ctypes.addressof(obj), 5))
del m, mb
arr = (ctypes.c_char * 2)(b"x", b"y")
ctypes.resize(arr, 8)
m = memoryview(arr)
print(ctypes.sizeof(arr), m.nbytes, m.shape, len(arr), m.tobytes())
del m
try:
    ctypes.resize(arr, 1)
except ValueError as e:
    print(e)
i = ctypes.c_int(7)
ctypes.resize(i, 16)
print(ctypes.sizeof(i), memoryview(i).nbytes, i.value)
