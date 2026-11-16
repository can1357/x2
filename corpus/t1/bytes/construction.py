# tier: 1
# features: bytes, bytearray
# expect: stdout
print(bytes(3), bytes([0, 127, 255]), bytes("é😀", "utf-8"))
print(bytearray(2), bytearray([65, 255]))
