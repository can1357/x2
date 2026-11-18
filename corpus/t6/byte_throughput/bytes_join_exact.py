# tier: 6
# features: bytes, bytearray
# expect: stdout
import hashlib

def digest(data):
    return hashlib.sha1(bytes(data)).hexdigest()[:12]

big = bytes(range(251)) * 900
parts = [b'q' * 65536] * 9
for sep in (b'', b'-', b'<sep>'):
    for seq in (parts, tuple(parts), [b'a'], (b'', b''), [], [b'x', b'', b'y']):
        out = sep.join(seq)
        print(sep, type(seq).__name__, len(out), digest(out))

class Sub(bytes):
    pass

print(b'+'.join([b'a', Sub(b'b'), bytearray(b'c'), memoryview(b'd')]))
print(bytearray(b'+').join([b'a', b'b']))
try:
    b''.join([b'a', 'b'])
except TypeError as e:
    print('join', e)

# Builds from megabyte sources.
ba2 = bytearray(b'z') * (1 << 20)
print(len(bytes(ba2)), digest(bytes(ba2)), len(bytearray(big)), digest(bytearray(big)))
