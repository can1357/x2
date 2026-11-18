# tier: 6
# features: struct, pack
# expect: stdout
# struct.pack through the per-call format cache: immediate ints and bools, __index__ objects,
# the cache cleared and refilled, a Struct reinitialised by a conversion callback mid-pack.
import struct


def attempt(fn, *args, **kwargs):
    try:
        return fn(*args, **kwargs)
    except Exception as error:
        return f'{type(error).__name__}: {error}'


class I(int):
    pass


class Index(int):
    def __index__(self):
        return int(self)


fmt = '<IHQ'
for i in (0, 1, 2**16 - 1, 2**32 - 1):
    print(struct.pack(fmt, i, i & 0xffff, i), struct.pack(b'<IHQ', i, i & 0xffff, i))
print(struct.pack('<b?q', True, 2, False), struct.pack('>hHiq', -1, Index(7), I(-5), Index(-2**63)))
print(attempt(struct.pack, '<B', 256), attempt(struct.pack, '<b', -129), attempt(struct.pack, '<I', -1))
print(attempt(struct.pack, '<h', 1.5), attempt(struct.pack, '<Q', 2**64), attempt(struct.pack, '<q', Index(2**63)))
print(struct.pack('@bq', 1, 2), struct.pack('=bq', 1, 2), struct.pack('!3sxp', b'ab', b'xyz'))
packed = struct.pack(fmt, 1, 2, 3)
for spelling in ('<I', b'<I', '<I', '>I'):
    print(struct.pack(spelling, 258), struct.unpack(spelling, b'\x00\x00\x01\x02'), struct.calcsize(spelling))
struct._clearcache()
print(struct.pack('<I', 7), struct.unpack('<I', b'\x07\x00\x00\x00'))
for n in range(120):
    struct.pack(f'<{n}x')
print(struct.pack(fmt, 9, 8, 7), struct.unpack(fmt, struct.pack(fmt, 9, 8, 7)))


class Grow:
    def __index__(self):
        S2.__init__('<QQQ')
        return 1


S2 = struct.Struct('<I')
print(attempt(S2.pack, Grow()), S2.format)


class Shrink:
    def __index__(self):
        S3.__init__('<B')
        return 2


S3 = struct.Struct('<QQ')
print(attempt(S3.pack, Shrink(), 3), S3.format, S3.size)
