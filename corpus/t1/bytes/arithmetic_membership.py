# tier: 1
# features: bytes, bytes
# expect: stdout
b = b"ab"
print(b + b"cd", b * 2, b * -1)
print(97 in b, b"ab" in b, b"" in b, 0 not in b)
