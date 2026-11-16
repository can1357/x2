# tier: 1
# features: bytes, bytes
# expect: stdout
b = "é😀".encode()
print(b, b.decode(), b.decode("ascii", "replace"))
print(b"a\xffb".decode("ascii", "ignore"))
