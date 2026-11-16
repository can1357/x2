# tier: 1
# features: bytes, bytearray
# expect: stdout
b = bytearray(b"abc")
b[0] = 255
b.append(0)
b.extend(b"xy")
print(b, b.pop(), b)
b.reverse()
print(b)
