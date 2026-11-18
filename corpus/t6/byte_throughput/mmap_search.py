# tier: 6
# features: mmap
# expect: stdout
import mmap, os, tempfile
fd, path = tempfile.mkstemp()
os.write(fd, (b'abc\xffdef\x00' * 5000) + b'needle' + b'\xff' * 10)
os.close(fd)
with open(path, 'r+b') as f:
    m = mmap.mmap(f.fileno(), 0)
    size = len(m)
    for needle in (b'needle', b'\xffdef', b'abc', b'', b'zzz', b'\xff' * 10, b'\xff' * 11):
        print(needle, m.find(needle), m.rfind(needle), m.find(needle, 100), m.rfind(needle, 0, 100),
              m.find(needle, -20), m.rfind(needle, -20, -3), m.find(needle, size + 5))
    m.seek(17)
    print(m.find(b'abc'), m.find(memoryview(b'def')), m.find(bytearray(b'\x00a')))
    m.close()
os.unlink(path)
