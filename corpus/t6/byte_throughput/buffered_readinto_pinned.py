# tier: 6
# features: io, bufferedreader, fileio, memoryview, buffer_protocol
# expect: stdout
import array, io, os, tempfile
fd, path = tempfile.mkstemp()
data = bytes((i * 7 + 3) & 0xff for i in range(50000))
os.write(fd, data); os.close(fd)
class Raw(io.FileIO):
    def readinto(self, buffer):
        return super().readinto(buffer)
for raw in (io.FileIO, Raw):
    with io.BufferedReader(raw(path, 'rb'), 1000) as f:
        b = bytearray(7); print(f.readinto(b), bytes(b))
        m = memoryview(bytearray(2500))
        print(f.readinto(m[100:2400]), bytes(m[100:104]), bytes(m[:2]))
        a = array.array('i', [0] * 300)
        print(f.readinto(a), a[0] & 0xffff, a.itemsize)
        print(f.readinto1(bytearray(5000)), f.readinto1(bytearray(5000)), f.readinto(bytearray(0)))
        big = bytearray(60000)
        n = f.readinto(big)
        print(n, f.tell(), big[n - 1:n + 1], f.readinto(bytearray(10)))
for bad in (b'abc', None, memoryview(bytearray(10))[::2], memoryview(b'xyz'), 'str', 5):
    for name in ('readinto', 'readinto1'):
        with open(path, 'rb') as f:
            try:
                getattr(f, name)(bad)
            except Exception as e:
                print(name, type(e).__name__, e)
f = open(path, 'rb'); f.close()
try:
    f.readinto(bytearray(4))
except ValueError as e:
    print('ValueError', e)
class Grow(io.FileIO):
    def readinto(self, buffer):
        try:
            target.extend(b'!')
        except BufferError as e:
            print('resize', e)
        return super().readinto(buffer)
target = bytearray(3000)
with io.BufferedReader(Grow(path, 'rb'), 1000) as f:
    print(f.readinto(target), len(target), target[:2] == data[:2])
# PEP 688 exporters: acquired once per call, released after it
class Exporter:
    def __init__(self, data):
        self.data = data
    def __buffer__(self, flags):
        print('acquire', flags & 1)
        return memoryview(self.data)
    def __release_buffer__(self, view):
        print('release')
with open(path, 'rb') as f:
    e = Exporter(bytearray(4))
    print(f.readinto(e), e.data, f.readinto(Exporter(bytearray(2000))))
    try:
        f.readinto(Exporter(b'ro'))
    except TypeError as e:
        print(e)
os.unlink(path)
