# tier: 6
# features: zlib, compression, zlib-oracle-version
# expect: stdout
# Streaming compression output per call: flush modes, dictionaries, copies. The bytes are the
# oracle's zlib build's: run.py skips this test when x2's differs
# (library_independent_streams.py checks what every libz guarantees).
import zlib

data = b''.join(b'record %05d payload ' % i for i in range(3000))
c = zlib.compressobj(9, zlib.DEFLATED, -12)
pieces = []
for start in range(0, len(data), 9000):
    pieces.append(c.compress(data[start:start + 9000]))
    mode = (zlib.Z_SYNC_FLUSH, zlib.Z_FULL_FLUSH, zlib.Z_PARTIAL_FLUSH, zlib.Z_BLOCK)[start // 9000 % 4]
    pieces.append(c.flush(mode))
pieces.append(c.flush())
print([len(piece) for piece in pieces])
print(pieces[1].hex()[-16:], pieces[-1].hex())
assert zlib.decompress(b''.join(pieces), -12) == data

c = zlib.compressobj(zdict=b'record payload ')
first = c.compress(data[:500])
copy = c.copy()
tail = copy.flush()
print(first, (first + c.flush()).hex()[:40], len(tail))
print(zlib.decompressobj(zdict=b'record payload ').decompress(first + tail) == data[:500])

c = zlib.compressobj(1)
print(c.compress(bytes(100000)).hex(), c.flush(zlib.Z_SYNC_FLUSH).hex()[:30], c.flush().hex())
d = zlib.decompressobj()
out = d.decompress(zlib.compress(data, 6), 1000)
print(len(out), len(d.unconsumed_tail), d.eof)
print(len(d.flush(1)), d.eof, d.unused_data, d.flush(), d.unconsumed_tail)
