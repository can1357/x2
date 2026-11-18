# tier: 6
# features: io, os, memoryview
# expect: stdout
import io, os, tempfile
fd, path = tempfile.mkstemp()
payload = bytes(range(256)) * 300
os.write(fd, payload)
os.close(fd)
with open(path, 'rb', buffering=0) as f:
    sizes = [f.read(n) for n in (0, 1, 2, 100, 40000, 50000, 10)]
    print([len(s) for s in sizes], sizes[0], sizes[1], sizes[-1], type(sizes[3]).__name__)
    print(b''.join(sizes) == payload, f.read(5), f.read())
fd = os.open(path, os.O_RDONLY)
chunks = [os.read(fd, n) for n in (1, 0, 255, 70000, 100000, 3)]
print([len(c) for c in chunks], b''.join(chunks) == payload, os.read(fd, 10))
os.close(fd)
r, w = os.pipe()
os.set_blocking(r, False)
try:
    os.read(r, 10)
except BlockingIOError as e:
    print('BlockingIOError', e.errno > 0)
os.write(w, b'pipe!')
print(os.read(r, 1 << 20))
os.close(r); os.close(w)
with open(path, 'rb', buffering=0) as f:
    print(f.read(-1) == payload, f.read(4))
os.unlink(path)
m = memoryview(bytearray(range(24)))
c = m.cast('B', (2, 3, 4))
print(c.shape, c.strides, c.ndim, c.format, c.tolist()[1][2], c == m.cast('B', (2, 3, 4)))
print(c.cast('B').shape, m.cast('i').shape, m.cast('i').strides, m[::3].strides, m[::3].tolist())
print(m == memoryview(bytes(range(24))), m[1:4] == b'\x01\x02\x03', m.cast('H')[1:3].tolist())
z = memoryview(bytearray(b'abcdef')).cast('c')
print(z.format, z.shape, z[1], bytes(z[::2]))
