# tier: 6
# features: io, unicode
# expect: stdout
import io

# StringIO: newline modes, appends, overwrites and writes past the end.
for newline in ('\n', None, '', '\r', '\r\n'):
    s = io.StringIO('a\nb\r\nc\rd\xe9\u20ac\n\U0001f600', newline=newline)
    print(repr(newline), list(s), s.newlines)
    s.seek(0)
    print([s.readline(2), s.readline(), s.readline(-1)])
    s = io.StringIO(newline=newline)
    s.write('x\r\ny\rz\n')
    s.write('\xe9\n')
    print(repr(s.getvalue()), s.tell(), s.newlines)
s = io.StringIO()
for piece in ('abc', '\xe9t\xe9', '\u20ac', '', '\U0001f600!', 'x' * 20):
    print(s.write(piece), end=' ')
print(repr(s.getvalue()), s.tell())
s.seek(2)
s.write('ZZ\u0100')
s.seek(40)
s.write('end')
print(repr(s.getvalue()), s.tell())
s.seek(0)
print(list(s))
s = io.StringIO('caf\xe9\nline two\nno end')
print(s.readline(), s.readline(3), s.read(), repr(s.readline()))
class Sub(io.StringIO):
    def readline(self, *args):
        return super().readline(*args).upper()
print(list(Sub('ab\ncd')))
