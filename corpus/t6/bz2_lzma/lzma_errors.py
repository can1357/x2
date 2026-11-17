# tier: 6
# features: lzma, compression, exceptions
# expect: stdout
# lzma corrupt and truncated input, invalid options and filter specifiers.
import lzma
import _lzma


def attempt(label, action):
    try:
        result = action()
    except Exception as error:
        print(label, type(error).__name__, error)
    else:
        print(label, 'ok', type(result).__name__)


packed = lzma.compress(b'payload' * 100)
attempt('truncated', lambda: lzma.decompress(packed[:-5]))
attempt('corrupt', lambda: lzma.decompress(packed[:20] + b'\xff' * 10 + packed[30:]))
attempt('garbage', lambda: lzma.decompress(b'not an xz stream'))
attempt('xz format', lambda: lzma.decompress(packed, lzma.FORMAT_ALONE))
attempt('memlimit', lambda: lzma.decompress(packed, memlimit=1024))
attempt('trailing junk', lambda: lzma.decompress(packed + b'junk'))
attempt('format', lambda: lzma.LZMACompressor(format=9))
attempt('check alone', lambda: lzma.LZMACompressor(format=lzma.FORMAT_ALONE, check=lzma.CHECK_CRC32))
attempt('check id', lambda: lzma.LZMACompressor(check=5))
attempt('preset', lambda: lzma.LZMACompressor(preset=11))
attempt('preset alone', lambda: lzma.LZMACompressor(format=lzma.FORMAT_ALONE, preset=11))
attempt('both', lambda: lzma.LZMACompressor(preset=1, filters=[{'id': lzma.FILTER_LZMA2}]))
attempt('raw no filters', lambda: lzma.LZMACompressor(format=lzma.FORMAT_RAW))
attempt('no id', lambda: lzma.LZMACompressor(filters=[{'preset': 1}]))
attempt('bad id', lambda: lzma.LZMACompressor(filters=[{'id': 2}]))
attempt('bad key', lambda: lzma.LZMACompressor(filters=[{'id': lzma.FILTER_LZMA2, 'level': 1}]))
attempt('bad dist', lambda: lzma.LZMACompressor(filters=[{'id': lzma.FILTER_DELTA, 'dist': 'x'}]))
attempt('dist range', lambda: lzma.LZMACompressor(filters=[{'id': lzma.FILTER_DELTA, 'dist': 300}, {'id': lzma.FILTER_LZMA2}]))
attempt('not a dict', lambda: lzma.LZMACompressor(filters=[5]))
attempt('too many', lambda: lzma.LZMACompressor(filters=[{'id': lzma.FILTER_DELTA}] * 5))
attempt('no lzma', lambda: lzma.LZMACompressor(filters=[{'id': lzma.FILTER_DELTA}]))
attempt('alone chain', lambda: lzma.LZMACompressor(format=lzma.FORMAT_ALONE, filters=[{'id': lzma.FILTER_LZMA2}]))
attempt('raw memlimit', lambda: lzma.LZMADecompressor(format=lzma.FORMAT_RAW, memlimit=10))
attempt('xz filters', lambda: lzma.LZMADecompressor(filters=[{'id': lzma.FILTER_LZMA2}]))
attempt('negative memlimit', lambda: lzma.LZMADecompressor(memlimit=-1))
attempt('properties', lambda: lzma._decode_filter_properties(lzma.FILTER_LZMA2, b'\xff'))
attempt('properties id', lambda: lzma._encode_filter_properties({'id': 77}))
decoder = _lzma.LZMADecompressor()
decoder.decompress(packed)
attempt('after eof', lambda: decoder.decompress(b''))
compressor = _lzma.LZMACompressor()
compressor.flush()
attempt('after flush', lambda: compressor.compress(b'x'))
attempt('flush twice', compressor.flush)
attempt('error type', lambda: (lzma.LZMAError.__module__, lzma.LZMAError.__mro__[1].__name__))
