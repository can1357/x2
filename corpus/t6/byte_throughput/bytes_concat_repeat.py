# tier: 6
# features: bytes, bytearray
# expect: stdout
import hashlib

def digest(data):
    return hashlib.sha1(bytes(data)).hexdigest()[:12]

b = bytes(range(256)) * 4
ba = bytearray(b)
# bytes and bytearray slices: types, capacity accounting, contents.
for seq in (b, ba):
    small = seq[3:67]
    print(type(small).__name__, len(small), digest(small), seq[::-7][:5], seq[5:2])

# Concatenation, repetition and join write every byte of the result.
big = bytes(range(251)) * 900
for left, right in [(b'', b''), (b'a', b''), (b'', b'b'), (b'ab', b'cd'), (big, b'!'),
                    (big, big), (bytearray(b'x'), b'yz'), (bytearray(big), big)]:
    out = left + right
    print(type(out).__name__, len(out), digest(out))
s = b''
for i in range(3000):
    s = s + b'abcdefgh'
print(len(s), digest(s))
for unit, n in [(b'', 5), (b'x', 0), (b'x', 1), (b'x', 7), (b'ab', 1 << 16), (b'abc', 100001),
                (bytearray(b'xy'), 3), (bytearray(), 4), (big, 3)]:
    out = unit * n
    print(type(out).__name__, len(out), digest(out))
