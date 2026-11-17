# tier: 6
# features: array, slicing
# expect: stdout
from array import array
a = array("h", [5, -3, 7, 7, 0])
a.append(1); a.extend([2, 3]); a.insert(-100, 9); a.insert(100, 8)
print(a, a.count(7), a.index(7), a.index(7, 3), a.pop(), a.pop(0))
a.remove(7); a.reverse()
print(a, a[1:4], a[::-2], a[-1], len(a))
a[1:3] = array("h", [40, 41, 42])
del a[::3]
print(a, a.tolist(), a.itemsize, a.typecode)
for bad in [lambda: a.index(99), lambda: a.remove(99), lambda: array("h").pop(), lambda: a[100],
            lambda: a.__setitem__(slice(1, 2), [1]), lambda: a + array("i"), lambda: a.extend(array("b"))]:
    try:
        bad()
    except (ValueError, IndexError, TypeError) as error:
        print(type(error).__name__ + ":", error)
