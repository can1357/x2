# tier: 6
# features: zlib, exceptions
# expect: stdout
# CPython's zlib module over libz: dictionaries, ended streams, buffer sizes, checksums.
import zlib


def attempt(label, action):
    try:
        result = action()
    except Exception as error:
        print(label, type(error).__name__, error)
    else:
        print(label, 'ok', result if isinstance(result, (bytes, int, bool, tuple)) else type(result).__name__)


c = zlib.compressobj(zdict=b'hello world')
stream = c.compress(b'hello world hello') + c.flush()
attempt('compressobj zdict None', lambda: zlib.compressobj(zdict=None))
attempt('decompressobj zdict None', lambda: zlib.decompressobj(zdict=None))
attempt('empty zdict', lambda: zlib.decompressobj(zdict=b'').decompress(stream))
attempt('zdict bytearray', lambda: zlib.decompressobj(zdict=bytearray(b'hello world')).decompress(stream))
attempt('_Zlib needs dict', lambda: zlib._ZlibDecompressor(zdict=b'hello world').decompress(stream))
attempt('_Zlib zdict int', lambda: zlib._ZlibDecompressor(15, 1))
attempt('_Zlib raw zdict int', lambda: zlib._ZlibDecompressor(-15, 1))
attempt('wbits 8', lambda: zlib.compress(b'abc', 1, 8).hex())
attempt('wbits -8', lambda: zlib.compress(b'abc', 1, -8))
attempt('gzip zdict', lambda: zlib.compressobj(wbits=31, zdict=b'abc'))
attempt('bad method', lambda: zlib.compressobj(6, 7))
attempt('bad memlevel', lambda: zlib.compressobj(6, 8, 15, 10))
d = zlib.decompressobj()
d.decompress(zlib.compress(b'abc'))
attempt('first flush', lambda: d.flush())
attempt('after flush', lambda: d.decompress(b'x'))
attempt('copy after flush', lambda: d.copy())
attempt('second flush', lambda: d.flush())
c = zlib.compressobj()
c.compress(b'a')
c.flush()
attempt('flush after finish', lambda: c.flush(zlib.Z_SYNC_FLUSH))
attempt('flush no flush', lambda: c.flush(zlib.Z_NO_FLUSH))
attempt('bad flush mode', lambda: zlib.compressobj().flush(9))
attempt('bufsize 0', lambda: zlib.decompress(zlib.compress(b'xyz' * 9), bufsize=0))
attempt('flush length 0', lambda: zlib.decompressobj().flush(0))
attempt('adler empty max', lambda: zlib.adler32(b'', 0xffffffff))
attempt('crc empty max', lambda: zlib.crc32(b'', 0xffffffff))
attempt('checksums', lambda: (zlib.crc32(b'a' * 70000), zlib.adler32(b'b' * 70000, 7)))
attempt('versions', lambda: zlib.ZLIB_VERSION == zlib.ZLIB_RUNTIME_VERSION)
z = zlib._ZlibDecompressor()
packed = zlib.compress(b'q' * 5000)
attempt('max 0', lambda: (z.decompress(packed, 0), z.needs_input))
attempt('max 10', lambda: (len(z.decompress(b'', 10)), z.needs_input))
attempt('rest', lambda: (len(z.decompress(b'tail')), z.eof, z.unused_data, z.needs_input))
attempt('after eof', lambda: z.decompress(b''))
