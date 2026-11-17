# tier: 6
# features: py315, ctypes
# expect: stdout
# Structures, unions, bit fields, anonymous members, inheritance and byte order.
import ctypes
import pickle
import _ctypes


class Point(ctypes.Structure):
    _fields_ = [("x", ctypes.c_int), ("y", ctypes.c_int)]


class Packed(ctypes.Structure):
    _fields_ = [("a", ctypes.c_char), ("b", ctypes.c_double), ("c", ctypes.c_short)]


class Bits(ctypes.Structure):
    _fields_ = [("lo", ctypes.c_uint, 3), ("mid", ctypes.c_int, 5), ("hi", ctypes.c_uint, 24)]


class Num(ctypes.Union):
    _fields_ = [("i", ctypes.c_uint32), ("f", ctypes.c_float), ("b", ctypes.c_ubyte * 4)]


class Inner(ctypes.Structure):
    _fields_ = [("u", ctypes.c_short), ("v", ctypes.c_short)]


class Outer(ctypes.Structure):
    _anonymous_ = ("inner",)
    _fields_ = [("tag", ctypes.c_int), ("inner", Inner)]


class Point3(Point):
    _fields_ = [("z", ctypes.c_int)]


class BE(ctypes.BigEndianStructure):
    _fields_ = [("a", ctypes.c_uint16), ("b", ctypes.c_int32)]


p = Point(1, 2)
print(p.x, p.y, ctypes.sizeof(Point), ctypes.alignment(Point), bytes(p))
p.y = -5
print(p.y, Point(y=3).y, repr(Point.x), Point.x.offset, Point.y.size, Point.x.name, Point.y.type.__name__)
print(ctypes.sizeof(Packed), [(f.name, f.byte_offset, f.byte_size) for f in (Packed.a, Packed.b, Packed.c)])
b = Bits(5, -3, 1000)
print(b.lo, b.mid, b.hi, ctypes.sizeof(Bits), bytes(b).hex(), repr(Bits.mid), Bits.mid.is_bitfield)
n = Num(i=0x3F800000)
print(n.f, list(n.b), ctypes.sizeof(Num))
o = Outer(7, Inner(3, 4))
print(o.tag, o.u, o.v, o.inner.u, Outer.u.offset, Outer.inner.is_anonymous)
q = Point3(1, 2, 3)
print(q.x, q.y, q.z, ctypes.sizeof(Point3))
be = BE(0x1234, -2)
print(be.a, be.b, bytes(be).hex(), BE.__name__, type(BE).__name__)
print(_ctypes.buffer_info(Point), _ctypes.buffer_info(Bits), _ctypes.buffer_info(Num))
m, clone = memoryview(p), pickle.loads(pickle.dumps(Point(4, 5)))
print(m.format, m.itemsize, m.shape, m.nbytes, m.ndim, clone.x, clone.y, type(clone).__name__)
