# tier: 6
# features: io, bufferedreader, fileio
# expect: stdout
import io, os, tempfile
fd, path = tempfile.mkstemp()
data = bytes(range(256)) * 1000
os.write(fd, data)
os.close(fd)
for size in (1, 7, 4096, 8192, 100000):
    with open(path, 'rb', buffering=size if size > 1 else -1) as f:
        parts = [f.read(3), f.read1(5), f.peek(2)[:2], f.read(size), f.readline(), f.read()]
        print(size, [len(p) for p in parts], b''.join(parts[:2] + parts[3:]) == data, f.tell())
class Raw(io.FileIO):
    calls = 0
    def readinto(self, buffer):
        Raw.calls += 1
        return super().readinto(buffer)
with io.BufferedReader(Raw(path, 'rb'), 1024) as f:
    print(len(f.read(5000)), len(f.read()), Raw.calls > 3)
r, w = os.pipe()
os.set_blocking(r, False)
reader = io.BufferedReader(io.FileIO(r, 'rb'), 64)
print(reader.read(10), reader.read1(10), reader.peek(1))
os.write(w, b'abc\ndef')
print(reader.readline(), reader.read(2), reader.read(10))
reader.close()
os.close(w)
with open(path, 'rb') as f:
    f.seek(250000)
    print(len(f.read(100000)), f.read(5), f.tell())
os.unlink(path)
