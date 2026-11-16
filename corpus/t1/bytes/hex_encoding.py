# tier: 1
# features: bytes, bytes
# expect: stdout
b = bytes.fromhex("00 41 ff")
print(b, b.hex(), b.hex(":"), b.hex("-", 2))
print(bytearray.fromhex("aBcd"))
