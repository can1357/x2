# tier: 6
# features: bytes_methods, bytes, bytearray, rpartition
# expect: stdout
for cls in [bytes, bytearray]:
    for s in [b"", b"abab", b"a\tb\r\n"]:
        try:
            print(getattr(cls(s), "rpartition")(b"b"))
        except (ValueError, TypeError) as e:
            print(type(e).__name__)
