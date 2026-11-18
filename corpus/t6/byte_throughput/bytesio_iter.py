# tier: 6
# features: io, bytesio
# expect: stdout
import io
class B(io.BytesIO):
    def readline(self, *args):
        return b'override\n'
print(list(B(b'a\nb\n')), list(io.BytesIO(b'one\ntwo\n\nlast')), list(io.BytesIO(b'')))
b = io.BytesIO(b'x\ny\n')
print(next(b), b.tell(), next(b), b.read())
try:
    next(b)
except StopIteration:
    print('StopIteration')
b.close()
try:
    next(b)
except ValueError as e:
    print('ValueError', e)
g = io.BytesIO(b'line\n' * 1000)
print(sum(1 for _ in g), sum(len(line) for line in io.BytesIO(b'\r\n\n\r' * 3)))
print(list(io.BytesIO(bytearray(b'q\nr'))))
