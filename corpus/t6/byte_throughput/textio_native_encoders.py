# tier: 6
# features: io, unicode
# expect: stdout
import io, os, tempfile

# Inline encoders: Latin-1, ASCII and UTF-8 streams, newline translation, error handlers.
for encoding in ('latin-1', 'ascii', 'utf-8'):
    for newline in (None, '\n', '\r', '\r\n'):
        for errors in ('strict', 'replace', 'backslashreplace'):
            sink = io.BytesIO()
            f = io.TextIOWrapper(sink, encoding=encoding, errors=errors, newline=newline)
            out = []
            for text in ('plain\n', 'caf\xe9\nx', '\u20ac\n', '', 'a\ud800b\n', 'tail'):
                try:
                    out.append(f.write(text))
                except UnicodeEncodeError as e:
                    out.append((e.encoding, e.start, e.end, e.reason))
            f.flush()
            print(encoding, repr(newline), errors, out, sink.getvalue())
f = io.TextIOWrapper(io.BytesIO(), encoding='latin-1', line_buffering=True)
f.write('x\xe9y\n')
print(f.buffer.getvalue())
f = io.TextIOWrapper(io.BytesIO(), encoding='iso8859-1')
print(f.encoding, f.write('\xe9\xff'), f.flush(), f.buffer.getvalue())
path = os.path.join(tempfile.mkdtemp(), 'latin.txt')
w = open(path, 'w', encoding='latin-1')
for i in range(3000):
    w.write('ligne \xe9 %d\n' % i)
try:
    w.write('ok \u0100?')
except UnicodeEncodeError as e:
    print(e.encoding, e.start, e.end, e.reason)
w.close()
with open(path, 'rb') as f:
    blob = f.read()
print(len(blob), blob[:20], blob[-12:])
with open(path, encoding='latin-1') as f:
    print(sum(1 for _ in f))
os.unlink(path)
