# tier: 6
# features: bytes_methods, bytes, bytearray, translate, maketrans
# expect: stdout
table = bytes.maketrans(b"ab", b"XY")
for cls in [bytes, bytearray]:
    print(cls(b"abcab").translate(table, b"b"))
    print(cls(b"abc").translate(None, b"a"))
