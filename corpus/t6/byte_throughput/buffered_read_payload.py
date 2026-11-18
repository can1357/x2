# tier: 6
# features: io, bufferedreader, fileio
# expect: stdout
import io, os, tempfile
fd, path = tempfile.mkstemp()
data = bytes((i * 7 + 3) & 0xff for i in range(50000))
os.write(fd, data)
os.close(fd)
class Raw(io.FileIO):
    sizes = []
    def readinto(self, buffer):
        Raw.sizes.append(len(buffer))
        return super().readinto(buffer)
def show(*parts):
    print(*[(len(p), p[:3]) if isinstance(p, bytes) else p for p in parts])
# read(n): from the window, past it, whole blocks into the result, EOF, read(0)
for raw in (io.FileIO, Raw):
    Raw.sizes = []
    with io.BufferedReader(raw(path, 'rb'), 1000) as f:
        got = [f.read(0), f.read(10), f.read(990), f.read(2500), f.read(1), f.read(4321)]
        got += [f.read(30000), f.read(100000), f.read(5), f.read(0)]
        show(*got)
        print(b''.join(got) == data, f.tell(), Raw.sizes[:6])
    # read1: buffered bytes first, one raw read otherwise
    with io.BufferedReader(raw(path, 'rb'), 1000) as f:
        show(f.read1(3), f.read1(5000), f.read1(5000), f.read1(0), f.read1())
        f.seek(49990)
        show(f.read1(100), f.read1(100))
with open(path, 'rb') as f:
    for n in (-2, 1 << 62):
        try:
            f.read(n)
        except (ValueError, MemoryError, OverflowError) as e:
            print(type(e).__name__, e)
# BufferedRandom: a pending write is flushed before a read past the window
with open(path, 'r+b', buffering=1000) as f:
    show(f.read(10))
    print(f.write(b'WXYZ'), f.tell())
    show(f.read(3), f.read(2000), f.read1(7))
    f.seek(0, 2)
    print(f.write(memoryview(bytearray(b'end'))), f.tell(), f.write(b'.' * 2500), f.tell())
with open(path, 'rb') as f:
    blob = f.read()
    print(len(blob), blob[8:16], blob[-4:])
# non-blocking pipe: would-block before and after some bytes
r, w = os.pipe()
os.set_blocking(r, False)
reader = io.BufferedReader(io.FileIO(r, 'rb'), 64)
print(reader.read(10), reader.read(1000), reader.read1(5))
os.write(w, b'0123456789' * 20)
print(len(reader.read(1000)), reader.read(5))
os.write(w, b'abc' * 30)
print(len(reader.read(130)), reader.read(64))
reader.close()
os.close(w)
os.unlink(path)
