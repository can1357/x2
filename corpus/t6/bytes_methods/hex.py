# tier: 6
# features: bytes_methods, bytes, bytearray, hex, fromhex
# expect: stdout
for cls in [bytes, bytearray]:
    x = cls(b"\x01\x02\xab\xcd\xef")
    print(x.hex(), x.hex(":", 2), x.hex(":", -2))
    print(cls.fromhex("01 02\tab\ncd"))
    try:
        cls.fromhex("0 1")
    except ValueError as e:
        print(type(e).__name__)
