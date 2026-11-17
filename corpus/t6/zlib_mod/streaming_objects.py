# tier: 6
# features: zlib, streaming
# expect: stdout
import zlib
data = bytes(range(256)) * 40
c = zlib.compressobj()
pieces = [c.compress(data[:5000]), c.flush(zlib.Z_SYNC_FLUSH)]
d = zlib.decompressobj()
print(d.decompress(b"".join(pieces)) == data[:5000], d.eof)
pieces = [c.compress(data[5000:]), c.flush()]
print(d.decompress(b"".join(pieces)) == data[5000:], d.eof, d.unused_data)
packed = zlib.compress(data) + b"tail"
d = zlib.decompressobj()
out = b""
for i in range(len(packed)):
    out += d.decompress(packed[i:i + 1])
print(out == data, d.eof, d.unused_data, d.unconsumed_tail)
d = zlib.decompressobj()
first = d.decompress(packed, 100)
print(len(first), len(d.unconsumed_tail) > 0, d.eof)
clone = d.copy()
print(first + d.decompress(d.unconsumed_tail) == data, clone.flush() == data[100:])
try:
    c.compress(b"more")
except zlib.error as error:
    print("error:", error)
