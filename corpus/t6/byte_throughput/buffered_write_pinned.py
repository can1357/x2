# tier: 6
# features: io, bufferedwriter, fileio, memoryview, buffer_protocol
# expect: stdout
import array, io, os, tempfile
fd, path = tempfile.mkstemp()
os.close(fd)
class Exporter:
    def __init__(self, data):
        self.data = data
    def __buffer__(self, flags):
        print('acquire', flags)
        return memoryview(self.data)
    def __release_buffer__(self, view):
        print('release')
class Recording(io.FileIO):
    def write(self, b):
        sizes.append((len(b), b.readonly))
        return super().write(b)
for raw in (io.FileIO, Recording):
    sizes = []
    with io.BufferedWriter(raw(path, 'wb'), 1000) as f:
        n = [f.write(b'abc'), f.write(bytearray(b'de')), f.write(memoryview(b'0123456789')[2:5])]
        n += [f.write(array.array('h', [1, 2])), f.write(b''), f.write(Exporter(b'zz'))]
        n += [f.write(bytes(range(256)) * 10), f.write(b'q' * 999), f.write(bytearray(b'r' * 1000))]
        print(n, f.tell(), sizes)
        for bad in ('text', memoryview(b'abcdef')[::2], None, 3):
            try:
                f.write(bad)
            except Exception as e:
                print(type(e).__name__, e)
        released = memoryview(b'x')
        released.release()
        try:
            f.write(released)
        except ValueError as e:
            print('ValueError', e)
    with open(path, 'rb') as f:
        out = f.read()
    print(len(out), out[:20], out[-3:])
    try:
        f.write(b'x')
    except ValueError as e:
        print('ValueError', e)
# non-blocking pipe: a write that cannot complete reports what it took
r, w = os.pipe()
os.set_blocking(w, False)
writer = io.BufferedWriter(io.FileIO(w, 'wb'), 1000)
total = 0
try:
    while True:
        total += writer.write(b'y' * 700)
except BlockingIOError as e:
    print('BlockingIOError', e.characters_written <= 700, total > 0)
os.close(r)
try:
    writer.close()
except Exception as e:
    print(type(e).__name__)
os.unlink(path)
