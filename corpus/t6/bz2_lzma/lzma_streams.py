# tier: 6
# features: lzma, compression
# expect: stdout
# lzma formats, presets, checks and filter chains round trip; incremental decoding.
import lzma

data = bytes(range(256)) * 40 + b'x2' * 1000
chain = [{'id': lzma.FILTER_DELTA, 'dist': 4}, {'id': lzma.FILTER_LZMA2, 'preset': 1}]
cases = [
    ('xz default', {}, {}),
    ('xz preset 0', {'preset': 0}, {}),
    ('xz extreme', {'preset': 9 | lzma.PRESET_EXTREME}, {}),
    ('xz crc32', {'check': lzma.CHECK_CRC32}, {}),
    ('xz sha256', {'check': lzma.CHECK_SHA256}, {}),
    ('xz none', {'check': lzma.CHECK_NONE}, {}),
    ('xz chain', {'filters': chain}, {}),
    ('xz x86', {'filters': [{'id': lzma.FILTER_X86}, {'id': lzma.FILTER_LZMA2}]}, {}),
    ('alone', {'format': lzma.FORMAT_ALONE}, {}),
    ('alone lzma1', {'format': lzma.FORMAT_ALONE, 'filters': [{'id': lzma.FILTER_LZMA1, 'lc': 2}]}, {}),
    ('raw', {'format': lzma.FORMAT_RAW, 'filters': chain}, {'format': lzma.FORMAT_RAW, 'filters': chain}),
]
for label, options, back in cases:
    packed = lzma.compress(data, **options)
    decoder = lzma.LZMADecompressor(**back)
    print(label, decoder.decompress(packed) == data, decoder.eof, decoder.check)
packed = lzma.compress(data, check=lzma.CHECK_CRC64)
decoder = lzma.LZMADecompressor()
print('check before', decoder.check)
out = decoder.decompress(packed[:30], 0)
print('zero', out, decoder.needs_input, decoder.eof, decoder.check)
out += decoder.decompress(packed[30:] + b'extra', 1000)
print('limited', len(out), decoder.needs_input, decoder.eof)
while not decoder.eof:
    out += decoder.decompress(b'', 3000)
print('done', out == data, decoder.unused_data, decoder.needs_input, decoder.check)
print('multi', lzma.decompress(packed + lzma.compress(b'tail', format=lzma.FORMAT_XZ)) == data + b'tail')
encoder = lzma.LZMACompressor()
pieces = [encoder.compress(data[i:i + 3000]) for i in range(0, len(data), 3000)]
print('incremental', lzma.decompress(b''.join(pieces) + encoder.flush()) == data)
print('properties', lzma._encode_filter_properties({'id': lzma.FILTER_LZMA2, 'dict_size': 1 << 20}))
print(lzma._decode_filter_properties(lzma.FILTER_LZMA1, b']\x00\x00\x10\x00'))
print(lzma._decode_filter_properties(lzma.FILTER_DELTA, b'\x07'))
print([lzma.is_check_supported(check) for check in range(17)])
