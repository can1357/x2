# tier: 6
# features: io
# expect: stdout
# readlines(hint): IOBase (and everything built on it) stops once the total exceeds the hint,
# BytesIO once it reaches it, reading its own lines without the subclass's readline/__next__.
import io, os, tempfile
data = 'one\ntwo\nthree\n'
path = os.path.join(tempfile.mkdtemp(), 'lines.txt')
with open(path, 'w') as f:
    f.write(data)
for hint in (0, 3, 4, 5, 7, 8, 9, -1, None):
    counts = [len(io.StringIO(data).readlines(hint)), len(io.BytesIO(data.encode()).readlines(hint))]
    with open(path, 'rb') as f:
        counts.append(len(f.readlines(hint)))
    with open(path, 'rb', buffering=0) as f:
        counts.append(len(f.readlines(hint)))
    with open(path) as f:
        counts.append(len(f.readlines(hint)))
    counts.append(len(io.TextIOWrapper(io.BytesIO(data.encode())).readlines(hint)))
    print(hint, counts)
os.unlink(path)
os.rmdir(os.path.dirname(path))
class Index:
    def __index__(self):
        return 4
for cls, payload in ((io.BytesIO, b'ab\ncd\n'), (io.StringIO, 'ab\ncd\n')):
    for arg in (1.5, 'x', Index(), True, 2**70):
        try:
            print(cls.__name__, cls(payload).readlines(arg))
        except (TypeError, OverflowError) as e:
            print(cls.__name__, type(e).__name__, e)
    stream = cls(payload)
    stream.close()
    try:
        stream.readlines()
    except ValueError as e:
        print(cls.__name__, e)
    stream = cls(payload)
    print(stream.readlines(1), stream.tell(), stream.readlines(), stream.readlines())
class Bytes(io.BytesIO):
    def readline(self, *args):
        return b'X\n'
    def __next__(self):
        return b'Y\n'
print(Bytes(b'a\nb\n').readlines(), Bytes(b'a\nb\n').readlines(2))
class Text(io.StringIO):
    def __iter__(self):
        return iter(['P\n', 'Q\n'])
print(Text('a\nb\n').readlines(), Text('a\nb\n').readlines(2))
class Lines(io.IOBase):
    def __iter__(self):
        return iter([b'ab', b'cd', b'ef'])
print(Lines().readlines(4), Lines().readlines(3), Lines().readlines(0))
