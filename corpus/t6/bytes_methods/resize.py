# tier: 6
# features: bytes_methods, bytearray, resize
# expect: stdout
x = bytearray(b"abcd")
print(x.resize(2), x)
print(x.resize(5), x)
print(x.resize(0), x)
try:
    x.resize(-1)
except ValueError as e:
    print(type(e).__name__)
v = memoryview(x)
try:
    x.resize(3)
except BufferError as e:
    print(type(e).__name__)
v.release()
