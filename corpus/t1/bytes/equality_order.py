# tier: 1
# features: bytes, bytes, bytearray
# expect: stdout
print(b"a" == bytearray(b"a"), b"a" < b"b", b"a" == "a")
print(bytearray(b"a") < b"aa")
