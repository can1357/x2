# tier: 6
# features: memoryview
# expect: stdout

b = bytes(range(256)) * 4
mv = memoryview(b)

# Bounds converted through __index__, bool and big ints take the general path.
class Idx:
    def __init__(self, n):
        self.n = n
    def __index__(self):
        return self.n

print(mv[Idx(3):Idx(9)].tobytes(), mv[True:4].tobytes(), mv[-(1 << 80):2].tobytes(),
      len(mv[2:1 << 70]))

# A bound's __index__ may release the view: CPython slices it first.
class Releaser:
    def __init__(self, view):
        self.view = view
    def __index__(self):
        self.view.release()
        return 2

v = memoryview(bytes(10))
try:
    print(len(v[Releaser(v):5]))
except Exception as e:
    print(type(e).__name__, e)

# A released view and a 0-dim view reject slicing.
r = memoryview(b'abc')
r.release()
try:
    r[0:1]
except ValueError as e:
    print('released', e)
z = memoryview(b'\x01\x00\x00\x00').cast('i', [])
try:
    z[0:1]
except TypeError as e:
    print('0-dim', e)

# Multi-dimensional views slice their first dimension.
m2 = memoryview(bytes(range(24))).cast('B', [4, 6])
s2 = m2[1:3]
print(s2.shape, s2.strides, s2.tolist())
try:
    m2[1:3, 0:2]
except NotImplementedError as e:
    print('multi', e)

# Formatted views slice whole items.
mi = memoryview(bytearray(range(32))).cast('I')
si = mi[1:7:2]
print(si.format, si.itemsize, si.nbytes, si.strides, si.tolist())

