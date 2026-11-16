# tier: 6
# features: bytes_methods, bytearray
# expect: stdout
x = bytearray(b"abcdef")
x[::2] = b"XYZ"
print(x)
x[1:3] = b"1234"
print(x)
del x[::-2]
print(x)
try:
    x[::2] = b""
except ValueError as e:
    print(type(e).__name__)
