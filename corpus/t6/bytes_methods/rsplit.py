# tier: 6
# features: bytes_methods, bytes, bytearray, rsplit
# expect: stdout
for cls in [bytes, bytearray]:
    for s in [b"", b"abab", b"a\tb\r\n"]:
        try:
            print(getattr(cls(s), "rsplit")(b"b", 1))
        except (ValueError, TypeError) as e:
            print(type(e).__name__)
