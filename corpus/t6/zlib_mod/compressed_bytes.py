# tier: 6
# features: zlib, compression, zlib-oracle-version
# expect: stdout
# Compressed bytes are libz's: every level, window and container, strategies, memory levels,
# and libz's own edges (adler32 of nothing from an out-of-range start, an 8-bit window). They
# hold for the oracle's zlib build only: run.py skips this test when x2's differs
# (library_independent_streams.py checks what every libz guarantees).
import hashlib
import zlib

texts = [b'', b'a', b'hello world ' * 200, bytes(range(256)) * 40,
         b''.join(b'%d,%d;' % (i, i * i % 97) for i in range(4000))]
for text in texts:
    digest = hashlib.sha256()
    for level in range(-1, 10):
        for wbits in (9, 12, 15, -9, -15, 25, 31):
            digest.update(zlib.compress(text, level, wbits))
    print(len(text), len(zlib.compress(text)), digest.hexdigest()[:24])
print(zlib.compress(b'abcabcabc').hex(), zlib.compress(b'abc', 1, -15).hex())
print(zlib.compress(b'gzip!', wbits=31).hex())
print(zlib.adler32(b'', 0xffffffff), zlib.compress(b'abc', 1, 8).hex())
for strategy in (zlib.Z_DEFAULT_STRATEGY, zlib.Z_FILTERED, zlib.Z_HUFFMAN_ONLY,
                 zlib.Z_RLE, zlib.Z_FIXED):
    for mem_level in (1, 8, 9):
        c = zlib.compressobj(6, zlib.DEFLATED, 15, mem_level, strategy)
        packed = c.compress(texts[4]) + c.flush()
        print(strategy, mem_level, len(packed), hashlib.sha256(packed).hexdigest()[:16])
