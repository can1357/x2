# tier: 6
# features: struct, unpack
# expect: stdout
# struct.unpack/unpack_from/iter_unpack of exact bytes (read in place) and of the other sources.
import struct


def attempt(fn, *args, **kwargs):
    try:
        return fn(*args, **kwargs)
    except Exception as error:
        return f'{type(error).__name__}: {error}'


class B(bytes):
    pass


fmt = '<IHQ'
packed = struct.pack(fmt, 1, 2, 3)
print(struct.unpack(fmt, packed), struct.unpack(b'<IHQ', packed), struct.unpack('>IHQ', packed))
print(struct.unpack(fmt, B(packed)), struct.unpack(fmt, bytearray(packed)), struct.unpack(fmt, memoryview(packed)))
print(attempt(struct.unpack, fmt, packed[:-1]), attempt(struct.unpack, fmt, packed + b'\x00'))
print(struct.unpack('<bBhHiIqQ?', bytes(range(200, 231))))
print(struct.unpack('>bBhHiIqQ', bytes(range(220, 250))))
print(struct.unpack('<e f d', struct.pack('<e f d', 1.5, -2.25, 1e300)), struct.unpack('<4s p', b'abcd\x02')[0])
S = struct.Struct(fmt)
buffer = packed * 3
print([S.unpack_from(buffer, offset) for offset in range(0, len(buffer), S.size)])
print(S.unpack_from(buffer, offset=S.size), attempt(S.unpack_from, buffer, len(buffer) - 1))
print(list(struct.iter_unpack('<H', b'\x01\x00\x02\x00\xff\xff')), list(S.iter_unpack(bytearray(buffer))))
it = struct.iter_unpack('<HB', bytes(range(12)))
print(it.__length_hint__(), next(it), [row for row in it], it.__length_hint__(), attempt(next, it))
total = 0
for (v,) in struct.iter_unpack('>I', bytes(range(64))):
    total += v
print(total, [a + b + c for a, b, c in S.iter_unpack(memoryview(buffer))], list(iter(struct.iter_unpack('<B', b''))))
