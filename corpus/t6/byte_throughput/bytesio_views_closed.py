# tier: 6
# features: io, bytesio
# expect: stdout
import io

# writes and reads refused while a view is held, allowed after release
n = io.BytesIO(b'abc')
view = n.getbuffer()
try:
    n.write(b'x')
except BufferError as e:
    print('BufferError', e)
print(n.read(2), n.readline())
view.release()
print(n.write(b'x'), n.getvalue())
n.getbuffer()  # dropped at once: an unreachable view does not block the write
print(n.write(b'y'), n.getvalue())
# a view of the stream written into itself is refused
p = io.BytesIO(b'self')
pv = p.getbuffer()
try:
    p.write(pv)
except BufferError as e:
    print('BufferError', e)
pv.release()
# closed streams
q = io.BytesIO(b'data')
q.close()
for name, args in (('read', ()), ('read', (2,)), ('readline', ()), ('read1', ()), ('write', (b'x',)),
                   ('write', (b'',)), ('write', (bytearray(b'y'),))):
    try:
        getattr(q, name)(*args)
    except ValueError as e:
        print(name, 'ValueError', e)
try:
    next(q)
except ValueError as e:
    print('next ValueError', e)
# the size is converted before the closed check
try:
    q.read('x')
except TypeError as e:
    print('TypeError', e)
# subclasses keep their overrides; the unbound methods still read the payload
class Sub(io.BytesIO):
    def read(self, n=-1):
        return b'override'
s = Sub(b'one\ntwo\n')
print(s.read(), io.BytesIO.read(s, 2), s.readline(), list(s), s.readlines())
s.seek(0)
print(s.readlines(5), s.readlines())
try:
    io.BytesIO.read(io.StringIO('x'))
except TypeError as e:
    print('TypeError', e)
try:
    io.BytesIO.write(object(), b'x')
except TypeError as e:
    print('TypeError', e)
