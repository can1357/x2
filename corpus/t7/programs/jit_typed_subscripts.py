# tier: 7
# features: jit, loops, stdlib-array
# expect: stdout
from array import array


def write(seq, i, value):
    seq[i] = value
    return seq[i]


def raises(kind, f, *args):
    try:
        f(*args)
    except kind:
        return
    raise AssertionError(kind)


# Start the bytearray's live window after the base, then pin it with an alias.
b = bytearray(range(32))
del b[:5]
v = memoryview(b)[::-1]
for n in range(500):
    assert write(b, -1, n & 255) == v[0] == n & 255
    v[0] = 255 - (n & 255)
    assert b[-1] == v[0]
v.release()
b.extend(bytes(range(200)))
assert write(b, -len(b), 124) == 124
raises(IndexError, write, b, -len(b) - 1, 4)
raises(ValueError, write, b, len(b), 256)  # byte value is checked before bounds
raises(TypeError, write, bytes(b), 0, 0)


# Exercise the same traced sites on several widths, backing arrays and strided views.
for code, value in [('b', -128), ('H', 65535), ('i', -50000), ('Q', 2**63 + 9),
                    ('f', 1.25), ('d', -3.5)]:
    a = array(code, [0, 0, 0, 0])
    v = memoryview(a)[::-2]
    for n in range(250):
        assert write(a, -1, value) == v[0] == value
        assert write(v, -1, value) == a[1] == value
    raises(IndexError, write, v, len(v), value)
    v.release()
    raises(ValueError, write, v, 0, value)

ro = memoryview(b'abc')
raises(TypeError, write, ro, 0, 120)


class Overridden(bytearray):
    def __setitem__(self, i, value):
        super().__setitem__(i, value + 1)

    def __getitem__(self, i):
        return super().__getitem__(i) * 2


assert write(Overridden(b'x'), 0, 50) == 102


# Declining a trace must precede conversion. A callback can shrink the sequence
# and change where a negative index points; it must run exactly once.
a = array('i', [9, 8, 7])
events = []


class Index:
    def __index__(self):
        a.pop()
        events.append('index')
        return -1


assert a[Index()] == 8
assert events == ['index']
a[Index()] = 11
assert a.tolist() == [11] and events == ['index', 'index']


class Byte:
    def __index__(self):
        b.clear()
        events.append('byte')
        return 7


raises(IndexError, write, b, 0, Byte())
assert b == bytearray() and events == ['index', 'index', 'byte']
print('typed subscripts ok')
