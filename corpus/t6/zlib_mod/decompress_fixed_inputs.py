# tier: 6
# features: zlib
# expect: stdout
import zlib
streams = {
    "zlib": bytes.fromhex("789ccb48cdc9c95728cf2fca4901001a0b045d"),
    "raw": bytes.fromhex("cb48cdc9c95728cf2fca490100"),
    "gzip": bytes.fromhex("1f8b08000000000002ffcb48cdc9c95728cf2fca49010085114a0d0b000000"),
    "stored": bytes.fromhex("7801010500faff68656c6c6f062c0215"),
}
print(zlib.decompress(streams["zlib"]))
print(zlib.decompress(streams["raw"], -15))
print(zlib.decompress(streams["gzip"], 31), zlib.decompress(streams["gzip"], 47))
print(zlib.decompress(streams["stored"]), zlib.decompress(streams["zlib"], 0))
print(zlib.crc32(b"hello world"), zlib.adler32(b"hello world"), zlib.adler32(b""), zlib.crc32(b"", 5))
print(zlib.MAX_WBITS, zlib.DEFLATED, zlib.Z_BEST_COMPRESSION, zlib.Z_SYNC_FLUSH, zlib.Z_FINISH)
