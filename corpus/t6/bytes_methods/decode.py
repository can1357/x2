# tier: 6
# features: bytes_methods, bytes, bytearray, decode
# expect: stdout
for cls in [bytes, bytearray]:
    for mode in ["ignore", "replace", "backslashreplace", "surrogateescape"]:
        print(repr(cls(b"a\xffb").decode("utf-8", mode)))
    try:
        cls(b"\xff").decode()
    except UnicodeDecodeError as e:
        print(type(e).__name__)
