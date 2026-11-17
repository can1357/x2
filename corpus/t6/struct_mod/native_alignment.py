# tier: 6
# features: struct
# expect: stdout
import struct
for fmt in ["@bi", "@ib", "@hq", "<hq", ">hq", "!I", "@?d", "@e", "@P" if False else "@n", "@3sQ"]:
    print(fmt, struct.calcsize(fmt))
s = struct.Struct(">I2h")
print(s.format, s.size, s.pack(1, -1, 2), s.unpack(b"\x00\x00\x00\x05\xff\xff\x00\x01"))
try:
    struct.Struct("@j")
except struct.error as error:
    print("error:", error)
print(struct.pack("3x"), struct.pack("0s", b"zz"), struct.unpack("?", b"\x02"))
