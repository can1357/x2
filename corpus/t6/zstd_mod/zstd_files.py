# tier: 6
# features: zstd, zipfile, tarfile
# expect: stdout
# ZstdFile, and the Zstandard method of zipfile and tarfile, in memory.
import io
import tarfile
import zipfile
from compression import zstd

payload = b''.join(b'%06d\n' % i for i in range(20000))
buffer = io.BytesIO()
with zstd.ZstdFile(buffer, 'w', level=4) as f:
    f.write(payload[:50000])
    f.flush()
    f.write(payload[50000:])
raw = buffer.getvalue()
print(len(raw), raw[:4].hex())
with zstd.ZstdFile(io.BytesIO(raw)) as f:
    print(f.read(7), len(f.read()), f.tell())
with zstd.ZstdFile(io.BytesIO(raw + zstd.compress(b'second'))) as f:
    print(f.read()[-6:])
    f.seek(3)
    print(f.read(4))
archive = io.BytesIO()
with zipfile.ZipFile(archive, 'w', zipfile.ZIP_ZSTANDARD) as z:
    z.writestr('a.txt', payload)
    z.writestr('b.txt', b'tiny', compresslevel=10)
with zipfile.ZipFile(io.BytesIO(archive.getvalue())) as z:
    info = z.getinfo('a.txt')
    print(info.compress_type, info.file_size, z.read('a.txt') == payload, z.read('b.txt'), z.testzip())
tar_buffer = io.BytesIO()
with tarfile.open(fileobj=tar_buffer, mode='w:zst') as tar:
    info = tarfile.TarInfo('payload.txt')
    info.size = len(payload)
    info.mtime = 0
    tar.addfile(info, io.BytesIO(payload))
with tarfile.open(fileobj=io.BytesIO(tar_buffer.getvalue()), mode='r:zst') as tar:
    print(tar.getnames(), tar.extractfile('payload.txt').read() == payload)
