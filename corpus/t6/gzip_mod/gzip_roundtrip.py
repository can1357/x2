# tier: 6
# features: gzip
# expect: stdout
import gzip, io
payload = b"gzip payload\n" * 500
packed = gzip.compress(payload, mtime=0)
print(packed[:4], gzip.decompress(packed) == payload)
print(gzip.decompress(packed + gzip.compress(b"second", mtime=0)) [-6:])
buffer = io.BytesIO()
with gzip.GzipFile(fileobj=buffer, mode="wb", mtime=0, filename="name.txt") as f:
    f.write(b"via file object\n")
    f.write(b"second line\n")
buffer.seek(0)
with gzip.GzipFile(fileobj=buffer) as f:
    print(f.readline(), f.read(), f.name == "")
try:
    gzip.decompress(b"not gzip data")
except gzip.BadGzipFile as error:
    print("BadGzipFile:", error)
try:
    gzip.decompress(packed[:-3])
except EOFError as error:
    print("EOFError:", error)
