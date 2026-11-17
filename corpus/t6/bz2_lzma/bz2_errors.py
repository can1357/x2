# tier: 6
# features: bz2, compression, exceptions
# expect: stdout
# bz2 corrupt and truncated input, misuse of compressor and decompressor objects.
import bz2
import _bz2


def attempt(label, action):
    try:
        result = action()
    except Exception as error:
        print(label, type(error).__name__, error)
    else:
        print(label, 'ok', result)


packed = bz2.compress(b'payload' * 100)
attempt('truncated', lambda: bz2.decompress(packed[:-5]))
attempt('corrupt', lambda: bz2.decompress(packed[:20] + b'\x00' * 20 + packed[40:]))
attempt('magic', lambda: bz2.decompress(b'BZh0' + packed[4:]))
attempt('garbage', lambda: bz2.decompress(b'not bzip2 data'))
attempt('trailing garbage', lambda: len(bz2.decompress(packed + b'junk')))
decompressor = _bz2.BZ2Decompressor()
attempt('bad stream', lambda: decompressor.decompress(b'BZh9' + b'\x31' * 30))
attempt('after error', lambda: decompressor.decompress(b''))
print(decompressor.eof, decompressor.needs_input, decompressor.unused_data)
compressor = _bz2.BZ2Compressor()
compressor.flush()
attempt('compress after flush', lambda: compressor.compress(b'x'))
attempt('flush twice', compressor.flush)
attempt('level 0', lambda: _bz2.BZ2Compressor(0))
attempt('level 10', lambda: _bz2.BZ2Compressor(10))
attempt('level keyword', lambda: _bz2.BZ2Compressor(compresslevel=5))
attempt('level str', lambda: _bz2.BZ2Compressor('9'))
attempt('decompressor args', lambda: _bz2.BZ2Decompressor(1))
attempt('str data', lambda: _bz2.BZ2Compressor().compress('text'))
attempt('max_length str', lambda: _bz2.BZ2Decompressor().decompress(b'', 'x'))
done = _bz2.BZ2Decompressor()
done.decompress(packed)
attempt('after eof', lambda: done.decompress(b'more'))
attempt('subclass', lambda: type('Sub', (_bz2.BZ2Compressor,), {}))
