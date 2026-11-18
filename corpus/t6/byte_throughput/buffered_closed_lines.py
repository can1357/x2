# tier: 6
# features: io, bufferedreader, fileio, iteration
# expect: stdout
import io, os, tempfile
fd, path = tempfile.mkstemp()
lines = b''.join(b'line %d %s\n' % (i, b'x' * (i % 37)) for i in range(3000)) + b'tail'
os.write(fd, lines)
os.close(fd)
def show(*parts):
    print(*[(len(p), p[:3]) if isinstance(p, bytes) else p for p in parts])
# closed checks: an exact FileIO's descriptor, a subclass's own `closed`
with open(path, 'rb', buffering=1000) as f:
    first = f.read(10)
    f.raw.close()
    show(f.read(5), f.read(985))
    for call in (lambda: f.read(1), f.readline, lambda: f.peek(1), lambda: next(f),
                 lambda: f.readinto(bytearray(3)), lambda: f.read1(2)):
        try:
            call()
        except ValueError as e:
            print('ValueError', e)
class Claims(io.FileIO):
    said = False
    @property
    def closed(self):
        return Claims.said
with io.BufferedReader(Claims(path, 'rb'), 1000) as f:
    f.read(1)
    Claims.said = True
    show(f.read(3), f.readline(), f.read(900))
    try:
        f.read(1000)
    except ValueError as e:
        print('ValueError', e)
    Claims.said = False
class Raw(io.FileIO):
    def readinto(self, buffer):
        return super().readinto(buffer)
# iteration: lines from the window, refills, raw closed with lines still buffered
for raw in (io.FileIO, Raw, Claims):
    with io.BufferedReader(raw(path, 'rb'), 512) as f:
        got = list(f)
        print(len(got), got[0], got[-2], got[-1], b''.join(got) == lines)
with io.BufferedReader(io.FileIO(path, 'rb'), 512) as f:
    print(next(f), f.readline(), f.readline(5), f.readline(-1), len(f.readlines()))
with io.BufferedReader(io.FileIO(path, 'rb'), 512) as f:
    next(f)
    f.raw.close()
    n = 0
    try:
        for line in f:
            n += 1
    except ValueError as e:
        print(n > 5, 'ValueError', e)
os.unlink(path)
