# tier: 6
# features: io, textiowrapper, readline
# expect: stdout
import io
lines = ['alpha\n', 'b\xe9ta\r\n', 'gamma\r', '\u20acuro\n', '\U0001f600 wide\r\n', 'last']
data = ''.join(lines)
for newline in (None, '', '\n', '\r', '\r\n'):
    for chunk in (1, 2, 3, 5, 64):
        for encoding in ('utf-8', 'utf-16-le'):
            raw = io.BytesIO(data.encode(encoding, 'surrogatepass'))
            t = io.TextIOWrapper(raw, encoding=encoding, newline=newline)
            t._CHUNK_SIZE = chunk
            got = []
            while True:
                line = t.readline()
                if not line:
                    break
                got.append(line)
            raw.seek(0)
            t2 = io.TextIOWrapper(raw, encoding=encoding, newline=newline)
            t2._CHUNK_SIZE = chunk
            reads = [t2.read(3), t2.readline(4), t2.readline(), t2.read(7), t2.read()]
            if chunk == 1 or chunk == 64:
                print(repr(newline), chunk, encoding[:5], got, reads, t.newlines)
            else:
                print(repr(newline), chunk, encoding[:5], len(got), sum(map(len, reads)))
t = io.TextIOWrapper(io.BytesIO(data.encode()), encoding='utf-8')
t._CHUNK_SIZE = 4
first = t.readline()
pos = t.tell()
second = t.readline()
t.seek(pos)
print(repr(first), repr(second), t.readline() == second, repr(t.read(5)), repr(t.read()))
t = io.TextIOWrapper(io.BytesIO(b'x' * 10000 + b'\n' + b'y' * 3), encoding='latin-1')
t._CHUNK_SIZE = 7
print(len(t.readline()), repr(t.readline()), repr(t.readline()))
t = io.TextIOWrapper(io.BytesIO(('\u0101' * 5000 + '\n') .encode()), encoding='utf-8')
t._CHUNK_SIZE = 3
print(len(t.read(4999)), repr(t.read(1)), repr(t.read(5)), repr(t.read()))
t = io.TextIOWrapper(io.BytesIO(b'abc\rdef'), encoding='ascii', newline='')
print([t.readline(), t.readline(), t.readline()])
