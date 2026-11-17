# tier: 6
# features: py315, ctypes
# expect: stdout
# Pointers, cast, byref, string_at/wstring_at, memmove/memset and memoryview_at.
import ctypes
import _ctypes


class Point(ctypes.Structure):
    _fields_ = [("x", ctypes.c_int), ("y", ctypes.c_int)]


a = (ctypes.c_int * 5)(7, 8, 3, 0, 9)
ip = ctypes.pointer(ctypes.c_int(10))
print(ip.contents.value, ip[0], type(ip).__name__, bool(ip), bool(ctypes.POINTER(ctypes.c_int)()))
ip[0] = 11
print(ip.contents.value, ctypes.POINTER(ctypes.c_int) is type(ip), ctypes.c_int.__pointer_type__ is type(ip))
pa = ctypes.cast(a, ctypes.POINTER(ctypes.c_int))
print(pa[0], pa[1], pa[:3], ctypes.cast(ctypes.c_void_p(ctypes.addressof(a)), ctypes.POINTER(ctypes.c_int))[4])
p = Point(1, 2)
pp = ctypes.pointer(p)
pp.contents.x = 99
print(p.x, pp[0].y, ctypes.addressof(pp.contents) == ctypes.addressof(p))
print(_ctypes.buffer_info(ctypes.POINTER(Point)), _ctypes.buffer_info(ctypes.POINTER(type(a))))
s = ctypes.create_string_buffer(b"abcdef")
w = ctypes.create_unicode_buffer("h\u00e9!")
print(ctypes.string_at(ctypes.addressof(s), 3), ctypes.string_at(s), ctypes.wstring_at(ctypes.addressof(w), 2))
dst = (ctypes.c_char * 4)()
ctypes.memmove(dst, b"wxyz", 4)
ctypes.memset(ctypes.byref(dst, 2), ord("!"), 2)
print(dst.raw, bytes(ctypes.memoryview_at(ctypes.addressof(dst), 4)), ctypes.byref(dst)._obj is dst)
view = ctypes.memoryview_at(ctypes.addressof(dst), 2, readonly=True)
print(view.readonly, bytes(view))
vp = ctypes.c_void_p(ctypes.addressof(p))
print(ctypes.cast(vp, ctypes.POINTER(Point)).contents.y, ctypes.cast(ip, ctypes.c_void_p).value != 0)
