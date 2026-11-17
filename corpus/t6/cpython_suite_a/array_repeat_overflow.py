# tier: 6
# features: array
# expect: stdout
# Repeating an array past the address space raises MemoryError at once
# (test_array.test_alloc_overflow).
import array
import sys

a = array.array("d", [-1] * 65536)
try:
    a *= sys.maxsize // 65536 + 1
except MemoryError:
    print("MemoryError inplace", len(a))
b = array.array("d", [2.71828183, 3.14159265, -1])
try:
    b * (sys.maxsize // 3 + 1)
except MemoryError:
    print("MemoryError repeat")
try:
    array.array("b", [1]) * sys.maxsize
except MemoryError:
    print("MemoryError bytes")
print(array.array("i", [1, 2]) * 3, len(array.array("i", [7]) * 0))
c = array.array("h", [5, 6])
c *= 2
print(c)
