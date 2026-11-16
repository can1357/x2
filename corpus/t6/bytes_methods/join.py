# tier: 6
# features: bytes_methods, bytes, bytearray, join
# expect: stdout
for cls in [bytes, bytearray]:
    print(cls(b"-").join([b"a", bytearray(b"b"), memoryview(b"c")]))
    try:
        cls(b"").join(["a"])
    except TypeError as e:
        print(type(e).__name__)
