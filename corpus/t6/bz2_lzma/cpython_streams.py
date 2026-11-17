# tier: 6
# features: bz2, lzma, compression
# expect: stdout
# Streams compressed by CPython 3.15.2 decode to the same bytes.
import bz2
import lzma

xz = bytes.fromhex('fd377a585a000004e6d6b4460200210116000000742fe5a3e0013f00185d00341949ee8de9148a6aa5d6b6a5f327582c21c2a4341c28000013c7263d0053e40a000134c00200000036b1a21fb1c467fb020000000004595a')
alone = bytes.fromhex('5d00008000ffffffffffffffff00309b0a4324c8b5fed84d30820c3ac1affffff8050000')
raw = bytes.fromhex('e0002c00125d0039183cabece125c7f762e31642f9f585800000')
sha = bytes.fromhex('fd377a585a00000ae1fb0ca10200210116000000742fe5a30100027368610000d600474b1b8e50d3633c91c0cf1efc454b79c9624a43fd7de441ee71745726ab00013303a181e44d189b4b9a01000000000a595a')
small = bytes.fromhex('425a6839314159265359727e6c8c000003998040001000300608102000310c0820699a9c44990f177245385090727e6c8c')
chain = [{'id': lzma.FILTER_DELTA, 'dist': 2}, {'id': lzma.FILTER_LZMA2, 'preset': 1}]
print(lzma.decompress(xz))
print(lzma.decompress(alone), lzma.decompress(alone, lzma.FORMAT_ALONE) == lzma.decompress(alone))
print(lzma.decompress(raw, lzma.FORMAT_RAW, filters=chain))
decoder = lzma.LZMADecompressor()
print(decoder.decompress(sha + xz), decoder.check, len(decoder.unused_data))
print(lzma.decompress(sha + xz + alone))
print(bz2.decompress(small), bz2.compress(b'small bz2') == small)
print(bz2.decompress(small * 3))
