# tier: 6
# features: io
# expect: stdout
import io, os, tempfile

# Closed checks: native file chains, closed raw objects, subclasses honoured.
path = os.path.join(tempfile.mkdtemp(), 'lines.txt')
with open(path, 'w', encoding='utf-8') as f:
    print(f.write('alpha\nbeta \xe9\ngamma\n'), f.closed)
f = open(path, encoding='utf-8')
print(repr(f.readline()), repr(next(f)))
f.buffer.raw.close()
for op in (f.readline, lambda: next(f), f.read):
    try:
        op()
    except ValueError as e:
        print('closed raw:', e)
f = open(path, encoding='utf-8')
f.close()
for op in (f.readline, f.read):
    try:
        op()
    except ValueError as e:
        print('closed:', e)

class Reader(io.BufferedReader):
    flip = False
    closed = property(lambda self: self.flip)
r = Reader(io.FileIO(path))
f = io.TextIOWrapper(r, encoding='utf-8')
print(repr(f.readline()))
r.flip = True
try:
    f.readline()
except ValueError as e:
    print('subclass closed:', e)
r.flip = False
print(repr(f.readline()))

class Raw(io.FileIO):
    flip = False
    closed = property(lambda self: self.flip)
raw = Raw(path)
f = io.TextIOWrapper(io.BufferedReader(raw), encoding='utf-8')
print(repr(f.readline()))
raw.flip = True
try:
    f.readline()
except ValueError as e:
    print('raw subclass closed:', e)
raw.flip = False
f = open(path, encoding='utf-8')
b = f.detach()
try:
    f.readline()
except ValueError as e:
    print('detached:', e)
print(repr(io.TextIOWrapper(b, encoding='utf-8').readline()))
