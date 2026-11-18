# tier: 6
# features: io, bytesio
# expect: stdout
import io

# reading everything from position 0 returns the shared value
data = b'shared payload' * 3
d = io.BytesIO(data)
print(d.read() is data, d.read() == b'')
d.seek(0)
print(d.read(-1) is data, d.getvalue() is data)
d.seek(1)
print(d.read() is data, len(d.read()))
e = io.BytesIO()
e.write(b'ab')
e.write(b'cd')
e.seek(0)
whole = e.read()
print(whole, e.getvalue())
e.write(b'ef')
print(e.getvalue(), whole)
# a whole readline of an unterminated single line is the value too
f = io.BytesIO(b'no newline')
print(f.readline(), f.readline())
