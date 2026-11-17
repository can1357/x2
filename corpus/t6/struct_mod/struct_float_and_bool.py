# tier: 6
# features: struct, floats
# expect: stdout
import struct
for value in [0.0, -0.0, 1.0, 65504.0, 65520.0, 1e-8, float("inf"), float("nan")]:
    for code in "efd":
        try:
            packed = struct.pack("<" + code, value)
            print(code, value, packed.hex(), struct.unpack("<" + code, packed)[0])
        except (OverflowError, struct.error) as error:
            print(code, value, type(error).__name__ + ":", error)
print(struct.pack("??", 0, "x"), struct.unpack("3?", b"\x00\x01\x05"))
