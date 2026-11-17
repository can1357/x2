# tier: 6
# features: zlib, streaming
# expect: stdout
import zlib
payload = b"abcdefgh" * 100
for mode in [zlib.Z_NO_FLUSH, zlib.Z_PARTIAL_FLUSH, zlib.Z_SYNC_FLUSH, zlib.Z_FULL_FLUSH, zlib.Z_BLOCK]:
    c = zlib.compressobj()
    first = c.compress(payload) + c.flush(mode)
    d = zlib.decompressobj()
    got = d.decompress(first)
    rest = c.flush()
    got += d.decompress(rest)
    print(mode, got == payload, d.eof)
c = zlib.compressobj()
c.compress(b"x")
try:
    c.flush(99)
except zlib.error as error:
    print("error:", error)
d = zlib.decompressobj()
print(d.decompress(b""), d.flush(), d.eof, d.unused_data, d.unconsumed_tail)
try:
    d.flush(0)
except ValueError as error:
    print("ValueError:", error)
