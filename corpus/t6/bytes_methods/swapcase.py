# tier: 6
# features: bytes_methods, bytes, bytearray, swapcase
# expect: stdout
for cls in [bytes, bytearray]:
    for s in [b"", b"aBC dEF", b"\xdf\xc0 a"]:
        result = getattr(cls(s), "swapcase")()
        print(type(result).__name__, result)
