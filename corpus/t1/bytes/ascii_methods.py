# tier: 1
# features: bytes, bytes
# expect: stdout
b = b" aZ\xff \t"
print(b.upper(), b.lower(), b.strip(), b.split())
print(b"abc".replace(b"", b"-"), b",".join([b"a", b"b"]))
