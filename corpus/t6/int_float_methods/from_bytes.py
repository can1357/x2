# tier: 6
# features: int_float_methods, int, from_bytes
# expect: stdout
for data in [b"", b"\x80", b"\xff\x00", [1, 2, 3]]:
    for order in ["big", "little"]:
        print(int.from_bytes(data, order), int.from_bytes(data, order, signed=True))
try:
    int.from_bytes([256])
except ValueError as e:
    print(type(e).__name__)
