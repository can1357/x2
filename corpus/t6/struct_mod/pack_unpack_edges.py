# tier: 6
# features: struct
# expect: stdout
import struct
print(struct.pack("<hHiIqQ", -1, 65535, -2**31, 2**32 - 1, -2**63, 2**64 - 1))
print(struct.pack(">e?xc3s5p", 1.5, True, b"z", b"abcdef", b"pas"), struct.calcsize("@bhi"), struct.calcsize("=bhi"))
print(struct.unpack("<d", struct.pack("<d", float("inf"))), struct.unpack("2H", b"\x01\x00\x02\x00"))
print(list(struct.iter_unpack("<h", b"\x01\x00\xff\xff")), struct.Struct("<3s").unpack(b"abc"))
for fmt, args in [("b", (128,)), ("H", (-1,)), ("i", ("x",)), ("3s", (1,)), ("q", (2**63,)), ("e", (1e10,)),
                  ("z", (1,)), ("2h", (1,))]:
    try:
        struct.pack(fmt, *args)
    except (struct.error, OverflowError, TypeError) as error:
        print(fmt, type(error).__name__ + ":", error)
try:
    struct.unpack("<i", b"abc")
except struct.error as error:
    print("error:", error)
buf = bytearray(8)
struct.pack_into("<hh", buf, 2, 7, -7)
print(buf, struct.unpack_from("<h", buf, 4))
