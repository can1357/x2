# tier: 1
# features: bytes, bytearray, slice
# expect: stdout
b = bytearray(b"abcdef")
b[1:3] = b"XYZ"
print(b)
b[::2] = b"1234"
print(b)
del b[::-2]
print(b)
