# tier: 6
# features: memoryview, buffer, struct, cpython_suite
# expect: stdout
# memoryview casts to and from the complex formats `Zf`/`Zd` (test_memoryview
# test_complex_types, test_compare_equal): items, tolist, equality, assignment and its errors.
import struct

floats = memoryview(struct.pack("FFF", 0.0, -1.5j, 1 + 2j)).cast("Zf")
doubles = memoryview(struct.pack("DDD", 0.0, -1.5j, 1 + 2j)).cast("Zd")
print(floats.format, floats.itemsize, floats.nbytes, doubles.format, doubles.itemsize)
print(floats.tolist(), doubles.tolist(), floats.tolist() == doubles.tolist(), doubles[2])
nan = memoryview(struct.pack("ZdZdZd", 1.0, 2.0, float("nan"))).cast("Zd")
print(nan == nan, floats == floats, floats == doubles)
target = memoryview(bytearray(16)).cast("Zd")
for value in (3, 2.5, 1 - 1j, "x", None, b"1"):
    try:
        target[0] = value
        print(repr(value), target[0])
    except (TypeError, ValueError) as error:
        print(repr(value), type(error).__name__, error)
small = memoryview(bytearray(8)).cast("@Zf")
small[0] = 1e300j
print(small.format, small[0], small.cast("B").tolist()[:4])
