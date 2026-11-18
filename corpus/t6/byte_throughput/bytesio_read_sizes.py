# tier: 6
# features: io, bytesio
# expect: stdout
import io


class Index:
    def __init__(self, n):
        self.n = n

    def __index__(self):
        return self.n


# read / readline sizes: small ints, bool, None, negative, __index__, big ints, bad types
b = io.BytesIO(b'0123456789\nabc\n\nxyz')
print(b.read(3), b.read(True), b.read(0), b.read(Index(2)), b.tell())
print(b.readline(), b.readline(2), b.readline(-5), b.readline(None), b.readline(), b.readline())
print(b.read(), b.read(5), b.readline(), b.tell())
b.seek(0)
print(b.read(2 ** 50), b.read(-(2 ** 62)), b.readline(2 ** 62))
b.seek(0)
print(b.read(-(2 ** 50)))
for big in (10 ** 30, -(10 ** 30)):
    try:
        b.read(big)
    except OverflowError as e:
        print('OverflowError', e)
for bad in ('3', 1.5, [1]):
    try:
        b.read(bad)
    except TypeError as e:
        print('TypeError', e)
    try:
        b.readline(bad)
    except TypeError as e:
        print('TypeError', e)
try:
    b.read(Index(1 << 70))
except OverflowError as e:
    print('OverflowError', e)
print(b.seek(100), b.read(), b.readline(), b.read(4), b.tell())
c = io.BytesIO(b'abcdef')
print(c.read1(2), c.read1(), c.read1(1), c.read1(-1))
# seek: whence 0/1/2 and bools, clamping at 0, overflow, bad whence, closed
s = io.BytesIO(b'0123456789')
print(s.seek(3), s.seek(2, 1), s.seek(-4, 2), s.seek(-50, 1), s.seek(True, True), s.seek(Index(4)))
for args in ((-1,), (0, 3), (2 ** 62, 1), (2 ** 63,), (1, 2 ** 40)):
    try:
        s.seek(2 ** 62)
        print(s.seek(*args))
    except (ValueError, OverflowError) as e:
        print(type(e).__name__, e)
s.close()
for args in ((0,), ('x',)):
    try:
        s.seek(*args)
    except (ValueError, TypeError) as e:
        print(type(e).__name__, e)
