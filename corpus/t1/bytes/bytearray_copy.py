# tier: 1
# features: bytes, bytearray
# expect: stdout
a = bytearray(b"abc")
b = a.copy()
c = bytes(a)
a[0] = 90
print(a, b, c, a == b, b == c)
