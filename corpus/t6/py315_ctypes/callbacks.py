# tier: 6
# features: py315, ctypes
# expect: stdout
# Python callables as C function pointers: qsort, narrow results, direct calls.
import ctypes

libc = ctypes.CDLL(None)
CMP = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.POINTER(ctypes.c_int), ctypes.POINTER(ctypes.c_int))
calls = []


def compare(a, b):
    calls.append(1)
    return (a[0] > b[0]) - (a[0] < b[0])


values = (ctypes.c_int * 6)(5, 1, 4, 2, 6, 3)
qsort = libc.qsort
qsort.restype = None
qsort.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_size_t, CMP]
callback = CMP(compare)
qsort(values, len(values), ctypes.sizeof(ctypes.c_int), callback)
print(list(values), len(calls) > 0, callback(ctypes.pointer(ctypes.c_int(3)), ctypes.pointer(ctypes.c_int(2))))
Twice = ctypes.CFUNCTYPE(ctypes.c_double, ctypes.c_double)
twice = Twice(lambda x: x * 2)
print(twice(1.25), type(twice).__name__, Twice.__mro__[1].__name__, Twice._flags_)
ByteFn = ctypes.CFUNCTYPE(ctypes.c_byte, ctypes.c_int)
print(ByteFn(lambda x: x)(-5), ByteFn(lambda x: x)(130))
Obj = ctypes.CFUNCTYPE(ctypes.py_object, ctypes.py_object)
print(Obj(lambda o: [o, o])("x"))
NoRet = ctypes.CFUNCTYPE(None, ctypes.c_int)
seen = []
print(NoRet(seen.append)(5), seen)
address = ctypes.cast(callback, ctypes.c_void_p).value
print(CMP(address)(ctypes.pointer(ctypes.c_int(1)), ctypes.pointer(ctypes.c_int(4))))
