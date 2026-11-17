# tier: 6
# features: zstd, compression
# expect: stdout
# compression.zstd: one-shot and streaming compression bytes, levels, options, frame info.
import hashlib
from compression import zstd
from compression.zstd import (CompressionParameter, ZstdCompressor, ZstdDecompressor,
                              get_frame_info, get_frame_size)

data = b''.join(b'line %d: %s\n' % (i, b'xyz' * (i % 7)) for i in range(5000))
print(zstd.zstd_version_info >= (1, 4, 5), zstd.COMPRESSION_LEVEL_DEFAULT)
for level in (-5, 1, 3, 9, 19):
    packed = zstd.compress(data, level)
    print(level, len(packed), hashlib.sha256(packed).hexdigest()[:16], zstd.decompress(packed) == data)
print(zstd.compress(b'hello').hex(), zstd.compress(b'').hex())
options = {CompressionParameter.checksum_flag: 1, CompressionParameter.window_log: 12,
           CompressionParameter.content_size_flag: 0}
packed = zstd.compress(data, options=options)
print(len(packed), get_frame_info(packed), get_frame_size(packed + b'zz'))
print(get_frame_info(zstd.compress(data)))

c = ZstdCompressor(level=5)
print(c.last_mode, c.CONTINUE, c.FLUSH_BLOCK, c.FLUSH_FRAME)
parts = [c.compress(data[:20000])]
print(c.last_mode, len(parts[0]))
parts.append(c.compress(data[20000:40000], ZstdCompressor.FLUSH_BLOCK))
print(c.last_mode, len(parts[1]))
parts.append(c.compress(data[40000:]))
parts.append(c.flush())
print(c.last_mode, [len(p) for p in parts])
c.set_pledged_input_size(5)
parts.append(c.compress(b'abcde', ZstdCompressor.FLUSH_FRAME))
print(parts[-1].hex(), get_frame_info(parts[-1]))
stream = b''.join(parts)
print(zstd.decompress(stream) == data + b'abcde')

d = ZstdDecompressor()
out = d.decompress(stream, 1000)
print(len(out), d.needs_input, d.eof)
out += d.decompress(b'', -1)
print(len(out), d.needs_input, d.eof, d.unused_data == parts[-1])
d = ZstdDecompressor()
print(len(d.decompress(stream[:10])), d.needs_input, d.unused_data)
