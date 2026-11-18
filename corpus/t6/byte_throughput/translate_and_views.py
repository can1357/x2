# tier: 6
# features: bytes, memoryview, io
# expect: stdout
import io, os, tempfile
data = bytes(range(256)) * 40 + b'hello world'
table = bytes.maketrans(b'abcdefgh', b'ABCDEFGH')
print(data.translate(table)[-11:], data.translate(None, b'lo')[-8:], len(data.translate(None, b'lo')))
print(data.translate(table, b'\x00\x01')[:4], bytearray(b'xyzxyz').translate(None, b'y'))
print(b''.translate(table), b'abc'.translate(None), bytearray(b'abc').translate(table, b''))
for bad in (b'short', 'str'):
    try:
        b'x'.translate(bad)
    except (ValueError, TypeError) as e:
        print(type(e).__name__, e)
ba = bytearray(b'abcdef')
m = memoryview(ba)
s = m[1:4]
m.release()
try:
    ba.append(1)
except BufferError as e:
    print('BufferError', e)
print(bytes(s), s.obj is ba)
s.release()
ba.append(103)
print(ba)
with memoryview(ba) as m:
    t = m[::2]
    print(bytes(t))
t.release()
ba.extend(b'!!')
print(ba)
fd, path = tempfile.mkstemp()
os.write(fd, bytes(range(256)) * 9000)
os.close(fd)
for size in (1, 1000, 65536, 300000, 2 << 20):
    buf = bytearray(size)
    total, crc = 0, 0
    with open(path, 'rb') as f:
        while n := f.readinto(buf):
            total += n
            crc = (crc * 31 + sum(buf[:n:4096])) % 1000003
    with open(path, 'rb', buffering=0) as f:
        raw = f.readinto(memoryview(buf)[:size // 2 or 1])
    print(size, total, crc, raw)
os.unlink(path)
bio = io.BytesIO(b'0123456789')
view = bytearray(4)
print(bio.readinto(view), view, bio.readinto(memoryview(view)[1:3]), view)
