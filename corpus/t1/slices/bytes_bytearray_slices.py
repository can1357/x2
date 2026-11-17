# tier: 1
# features: slicing, bytes, bytearray
# expect: stdout
b = bytes(range(10))
ba = bytearray(b)
print(b[::3], b[-2:], b[8:2:-2], list(b[:3]))
ba[2:5] = b""
print(ba)
ba[::3] = b"\xff" * len(ba[::3])
print(ba)
try:
    ba[::2] = b"x"
except ValueError as error:
    print("ValueError:", error)
del ba[1::2]
print(ba)
mv = memoryview(b)[::2]
print(bytes(mv), mv[1], mv.tolist())
