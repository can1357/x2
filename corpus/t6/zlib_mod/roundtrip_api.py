# tier: 6
# features: zlib
# expect: stdout
import zlib
data = b"".join(b"line %d of the payload\n" % i for i in range(300))
for level in (-1, 0, 1, 6, 9):
    for wbits in (15, -15, 31, 9):
        assert zlib.decompress(zlib.compress(data, level, wbits), wbits) == data
for strategy in range(5):
    c = zlib.compressobj(5, zlib.DEFLATED, 15, 8, strategy)
    assert zlib.decompress(c.compress(data) + c.flush()) == data
c = zlib.compressobj(zdict=b"line of the payload")
packed = c.compress(data) + c.flush()
print(zlib.decompressobj(zdict=b"line of the payload").decompress(packed) == data)
try:
    zlib.decompress(packed)
except zlib.error as error:
    print("error:", error)
print(len(zlib.compress(data)) < len(data) // 4, zlib.compress(b"") != b"")
print("round trips ok")
