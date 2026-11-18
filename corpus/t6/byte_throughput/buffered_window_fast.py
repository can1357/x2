# tier: 6
# features: io, bufferedreader, bufferedwriter, fileio, memoryview
# expect: stdout
import io, os, tempfile
fd, path = tempfile.mkstemp()
os.close(fd)
with open(path, 'wb', buffering=64) as f:
    m = memoryview(bytearray(b'abcdef'))
    print(f.write(m), f.write(m.cast('B', (2, 3))), f.write(m[1:1]))
    print(f.write(memoryview(b'x').cast('B', ())), f.write(m.cast('H')))
    print(f.write(bytearray()), f.write(b''), f.write(memoryview(b'Q' * 63)), f.tell())
    class Bytes(bytes): pass
    class Array(bytearray): pass
    print(f.write(Bytes(b'sub')), f.write(Array(b'arr')), f.write(memoryview(Array(b'mv'))))
    for bad in (m[::-1], memoryview(bytearray(12)).cast('B', (3, 4))[::2]):
        try:
            f.write(bad)
        except BufferError as e:
            print('BufferError', e)
with open(path, 'rb') as f:
    print(f.read())
with open(path, 'wb') as f:
    f.write(b''.join(b'%d\n' % i for i in range(200)))
class Reader(io.BufferedReader):
    def readline(self, limit=-1):
        line = super().readline(limit)
        return line and b'<' + line
    def read(self, n=-1):
        return b'[' + super().read(n)
with Reader(io.FileIO(path, 'rb'), 64) as f:
    print(f.readline(), f.read(3), next(f), f.readline(1), io.BufferedReader.read(f, 2))
    print(sum(1 for _ in f))
with open(path, 'rb', buffering=64) as f:
    f.read(1)
    for limit in (0, None, True, False, 2 ** 70, -1, 1, 3):
        try:
            print(repr(limit), f.readline(limit))
        except OverflowError as e:
            print(e)
    print(f.read(True), f.read(False), f.read(0), f.read(None)[:6])
with open(path, 'rb', buffering=64) as f:
    f.read(1)
    class Target(bytearray): pass
    t, b = Target(3), bytearray(2)
    print(f.readinto(t), t, f.readinto1(b), b, f.readinto(memoryview(b)), b)
    for bad in ('x', 1.5, [1]):
        for call in (f.read, f.readline):
            try:
                call(bad)
            except TypeError as e:
                print(type(e).__name__, e)
os.unlink(path)
