# tier: 1
# features: bytes, bytes
# expect: stdout
b = b"\x00A\xff"
print(len(b), b[0], b[-1], list(b), b[1:])
