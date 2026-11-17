# tier: 6
# features: zlib, errors
# expect: stdout
import zlib
good = bytes.fromhex("789ccb48cdc9c95728cf2fca4901001a0b045d")
cases = [good[:-1], good[:4], b"xyz", b"\x78\x9c\x07", b"\x78\x9c\x01\x00\x00\x00\x00",
         good[:-1] + bytes([good[-1] ^ 1]), b"\x79\x18", bytes.fromhex("030200")]
for i, data in enumerate(cases):
    try:
        zlib.decompress(data, -15 if i == 7 else 15)
    except zlib.error as error:
        print(i, "error:", error)
try:
    zlib.decompress(good, 8)
except zlib.error as error:
    print("error:", error)
try:
    zlib.decompress(good, 7)
except zlib.error as error:
    print("error:", error)
for bad in [lambda: zlib.compressobj(10), lambda: zlib.decompressobj(3), lambda: zlib.decompress(good, bufsize=-1)]:
    try:
        bad()
    except ValueError as error:
        print("ValueError:", error)
