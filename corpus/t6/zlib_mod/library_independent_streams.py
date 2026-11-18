# tier: 6
# features: zlib, compression
# expect: stdout
# What any libz guarantees for compressed_bytes.py's and streaming_bytes.py's inputs, whose exact
# bytes are the library's: round trips per level, window and container, container headers,
# deflateBound-sized output, flush modes ending decodable prefixes, dictionaries and copies.
import zlib

texts = [b'', b'a', b'hello world ' * 200, bytes(range(256)) * 40,
         b''.join(b'%d,%d;' % (i, i * i % 97) for i in range(4000))]
for text in texts:
    ok = True
    for level in range(-1, 10):
        for wbits in (9, 12, 15, -9, -15, 25, 31):
            packed = zlib.compress(text, level, wbits)
            ok &= zlib.decompress(packed, wbits) == text
            ok &= len(packed) <= len(text) + len(text) // 1000 + 64
            if 9 <= wbits <= 15:
                ok &= packed[0] & 0x0F == 8 and (packed[0] << 8 | packed[1]) % 31 == 0
            if wbits >= 25:
                ok &= packed[:3] == b'\x1f\x8b\x08'
    print(len(text), ok, len(zlib.compress(text, 0)) > len(text))
for strategy in (zlib.Z_DEFAULT_STRATEGY, zlib.Z_FILTERED, zlib.Z_HUFFMAN_ONLY, zlib.Z_RLE, zlib.Z_FIXED):
    for mem_level in (1, 8, 9):
        c = zlib.compressobj(6, zlib.DEFLATED, 15, mem_level, strategy)
        print(strategy, mem_level, zlib.decompress(c.compress(texts[4]) + c.flush()) == texts[4])
print(zlib.decompress(zlib.compress(b'abc', 1, 8)), zlib.adler32(b''), zlib.adler32(b'', 5))

data = b''.join(b'record %05d payload ' % i for i in range(3000))
c = zlib.compressobj(9, zlib.DEFLATED, -12)
d = zlib.decompressobj(-12)
seen = b''
for start in range(0, len(data), 9000):
    seen += d.decompress(c.compress(data[start:start + 9000]))
    mode = (zlib.Z_SYNC_FLUSH, zlib.Z_FULL_FLUSH, zlib.Z_PARTIAL_FLUSH, zlib.Z_BLOCK)[start // 9000 % 4]
    seen += d.decompress(c.flush(mode))
    print(mode, data.startswith(seen), len(seen) >= start + 9000 - 9000 * (mode == zlib.Z_BLOCK))
seen += d.decompress(c.flush())
print(seen == data, d.eof)
c = zlib.compressobj(zdict=b'record payload ')
first = c.compress(data[:500])
copy = c.copy()
tail = copy.flush()
print(zlib.decompressobj(zdict=b'record payload ').decompress(first + tail) == data[:500],
      zlib.decompressobj(zdict=b'record payload ').decompress(first + c.flush()) == data[:500])
c = zlib.compressobj(1)
print(zlib.decompress(c.compress(bytes(100000)) + c.flush(zlib.Z_SYNC_FLUSH) + c.flush()) == bytes(100000))
d = zlib.decompressobj()
out = d.decompress(zlib.compress(data, 6), 1000)
print(len(out), out == data[:1000], len(d.unconsumed_tail) > 0, d.eof)
rest = d.decompress(d.unconsumed_tail) + d.flush()
print(out + rest == data, d.eof, d.unused_data, d.unconsumed_tail)
