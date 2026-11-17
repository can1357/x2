# tier: 6
# features: zlib, gzip
# expect: stdout
import zlib
packed = zlib.compress(b"abcdef" * 100, wbits=-15)
d = zlib._ZlibDecompressor(-15)
print(d.needs_input, d.eof)
part = d.decompress(packed + b"extra", 10)
print(part, d.needs_input, d.eof)
rest = d.decompress(b"")
print(len(part + rest), d.eof, d.unused_data, d.needs_input)
try:
    d.decompress(b"x")
except EOFError as error:
    print("EOFError:", error)
d = zlib._ZlibDecompressor()
print(d.decompress(zlib.compress(b"q")[:3]), d.needs_input, d.eof)
