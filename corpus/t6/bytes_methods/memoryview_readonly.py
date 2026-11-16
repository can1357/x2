# tier: 6
# features: bytes_methods, memoryview, bytes
# expect: stdout
v = memoryview(b"abcd")
print(v.readonly, v.format, v.itemsize, v.ndim, v.shape, v.strides)
print(v[1:3].tobytes(), v == b"abcd")
try:
    v[0] = 65
except TypeError as e:
    print(type(e).__name__)
with memoryview(bytearray(b"ab")) as w:
    w[0] = 90
    print(w.tobytes())
try:
    w[0]
except ValueError as e:
    print(type(e).__name__)
