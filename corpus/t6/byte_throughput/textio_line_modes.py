# tier: 6
# features: io, unicode
# expect: stdout
import io

# TextIOWrapper line reading in each newline mode, lines crossing chunk boundaries.
data = 'one\ntwo\r\nthree\rfour\xe9\n\r\nlast \u20ac line\r'
plain = 'caf\xe9\r\nna\xefve\rline\n\n\r\rend'
for newline in (None, '', '\n', '\r', '\r\n'):
    for chunk in (1, 2, 3, 5, 8192):
        for text, encoding in ((data, 'utf-8'), (plain, 'latin-1'), (plain, 'utf-8')):
            raw = io.BytesIO(text.encode(encoding))
            f = io.TextIOWrapper(raw, encoding=encoding, newline=newline)
            f._CHUNK_SIZE = chunk
            lines = list(f)
            f.seek(0)
            calls = []
            while (line := f.readline()):
                calls.append(line)
            assert lines == calls, (newline, chunk, lines, calls)
            f.seek(0)
            limited = [f.readline(3), f.readline(), f.read(4), f.readline(-1), f.readline(0)]
            if chunk == 8192 or chunk == 2:
                print(repr(newline), chunk, encoding, lines, limited, f.newlines)
lat_data = ('caf\xe9 line\n' * 5 + 'sans fin').encode('latin-1')
for encoding in ('latin-1', 'utf-8', 'ascii'):
    f = io.TextIOWrapper(io.BytesIO(lat_data), encoding=encoding, errors='replace')
    print(encoding, [len(line) for line in f], repr(line))
f = io.TextIOWrapper(io.BytesIO(b'ab\ncd\nef'), encoding='utf-8')
print(repr(f.readline()), f.tell(), repr(f.read(1)), repr(f.readline()), f.tell(), repr(next(f)))
