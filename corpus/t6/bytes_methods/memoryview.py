# tier: 6
# features: bytes_methods, memoryview, bytearray
# expect: stdout
x = bytearray(b"abcd")
v = memoryview(x)
print(v[0], v[-1], v[::2].tobytes(), v.readonly, v.nbytes)
v[1:3] = b"XY"
print(x, v.tobytes(), v.tolist(), v.hex())
try:
    x.append(1)
except BufferError as e:
    print(type(e).__name__)
v.release()
x.append(1)
print(x)
try:
    v.tobytes()
except ValueError as e:
    print(type(e).__name__)
