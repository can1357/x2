"""Leaf declarations of struct (ADR 0223): module functions and Struct methods packing ints and
floats and unpacking bytes in hot loops, a raising pack inside a trace, and arguments
outside the declared kinds."""

import struct


def module_functions(n):
    total = 0.0
    errors = 0
    for i in range(n):
        packed = struct.pack("<I", i)
        total += struct.unpack("<I", packed)[0]
        total += struct.unpack("<d", struct.pack("<d", i * 0.5))[0]
        total += struct.unpack_from(">H", packed)[0] + struct.calcsize("<q")
        if i % 300 == 0:
            try:
                struct.pack("<B", i)
            except struct.error:
                errors += 1
    return total, errors


def struct_methods(n):
    word = struct.Struct("<i")
    pair = struct.Struct("<hh")
    total = 0
    for i in range(n):
        total += word.unpack(word.pack(i - 1000))[0]
        first, second = pair.unpack_from(b"\x01\x00\x02\x00\x03\x00", i % 3)
        total += first + second
        total += len(pair.pack(i % 100, 7))
    return total


class Index:
    def __index__(self):
        return 5


def outside_the_kinds():
    return [
        struct.pack("<I", Index()),
        struct.pack("<?", []),
        struct.unpack("<H", bytearray(b"\x01\x02")),
        struct.pack("<HH", 1, 2),
        struct.Struct("<f").pack(True),
    ]


print(module_functions(3000))
print(struct_methods(3000))
print(outside_the_kinds())
