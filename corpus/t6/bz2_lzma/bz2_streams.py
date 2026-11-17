# tier: 6
# features: bz2, compression
# expect: stdout
# bz2 round trips, incremental decoding with max_length, multi-stream input, unused_data.
import bz2
import hashlib

data = bytes(range(256)) * 40 + b'x2' * 1000
for level in (1, 5, 9):
    packed = bz2.compress(data, level)
    print(level, len(packed), hashlib.sha256(packed).hexdigest()[:16], bz2.decompress(packed) == data)
compressor = bz2.BZ2Compressor(3)
parts = [compressor.compress(data[i:i + 4096]) for i in range(0, len(data), 4096)]
packed = b''.join(parts) + compressor.flush()
print('incremental', [len(part) for part in parts], bz2.decompress(packed) == data)
decompressor = bz2.BZ2Decompressor()
out = decompressor.decompress(packed[:50], 7)
print('first', len(out), decompressor.needs_input, decompressor.eof)
out += decompressor.decompress(packed[50:] + b'trailing', 4000)
print('second', len(out), decompressor.needs_input, decompressor.eof, decompressor.unused_data)
while not decompressor.eof:
    chunk = decompressor.decompress(b'', 2500)
    out += chunk
    print('chunk', len(chunk), decompressor.needs_input, decompressor.eof)
print('done', out == data, decompressor.unused_data, decompressor.needs_input)
print('multi', bz2.decompress(packed + bz2.compress(b'second')) == data + b'second')
print('empty', bz2.compress(b'').hex(), bz2.decompress(bz2.compress(b'')))
feeder = bz2.BZ2Decompressor()
pieces = [feeder.decompress(packed[i:i + 1]) for i in range(len(packed))]
print('bytewise', b''.join(pieces) == data, sum(1 for piece in pieces if piece), feeder.eof)
