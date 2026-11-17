# tier: 6
# features: bz2, lzma, tarfile, compression
# expect: stdout
# tarfile r:bz2 / r:xz, BZ2File and LZMAFile over the native modules.
import bz2
import io
import lzma
import tarfile

members = {'a.txt': b'alpha\n' * 500, 'dir/b.bin': bytes(range(256)) * 20, 'empty': b''}
for mode in ('bz2', 'xz'):
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode='w:' + mode) as archive:
        for name, payload in members.items():
            info = tarfile.TarInfo(name)
            info.size = len(payload)
            info.mtime = 0
            archive.addfile(info, io.BytesIO(payload))
    buffer.seek(0)
    with tarfile.open(fileobj=buffer, mode='r:' + mode) as archive:
        names = archive.getnames()
        same = all(archive.extractfile(name).read() == members[name] for name in names)
        print(mode, names, same)
    buffer.seek(0)
    with tarfile.open(fileobj=buffer, mode='r:*') as archive:
        print(mode, 'auto', len(archive.getmembers()))
text = 'line %d\n'
stream = io.BytesIO()
with bz2.BZ2File(stream, 'wb', compresslevel=2) as handle:
    for number in range(300):
        handle.write((text % number).encode())
stream.seek(0)
with bz2.open(stream, 'rt') as handle:
    lines = handle.readlines()
print('bz2file', len(lines), lines[0], lines[-1], end='')
stream = io.BytesIO()
with lzma.LZMAFile(stream, 'wb', check=lzma.CHECK_CRC32) as handle:
    handle.write(b'x' * 100000)
stream.seek(0)
with lzma.open(stream, 'rb') as handle:
    handle.seek(99990)
    print('lzmafile', handle.read(), handle.tell())
