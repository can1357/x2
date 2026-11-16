# tier: 6
# features: bytes_methods, bytes, bytearray, strip
# expect: stdout
for cls in [bytes, bytearray]:
    for s in [b"", b"abab", b"a\tb\r\n"]:
        try:
            print(getattr(cls(s), "strip")(b"ab"))
        except (ValueError, TypeError) as e:
            print(type(e).__name__)
