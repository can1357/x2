# tier: 6
# features: io, bytesio
# expect: stdout
import array
import io


class Raw(bytes):
    pass


# writes: small appends, overwrite in the middle, overlap past the end, gaps of zeros
w = io.BytesIO()
for i in range(1000):
    w.write(b'abcdefghijklmnop')
print(w.tell(), len(w.getvalue()), w.getvalue()[:20], w.getvalue()[-5:])
w.seek(3)
print(w.write(b'XYZ'), w.tell(), w.getvalue()[:10])
w.seek(-2, 2)
print(w.write(b'1234'), w.tell(), w.getvalue()[-6:], len(w.getvalue()))
w.seek(len(w.getvalue()) + 5)
print(w.write(b'!'), w.getvalue()[-8:], len(w.getvalue()))
print(w.write(b''), w.tell(), w.write(b'z'), w.getvalue()[-3:])
# big writes
h = io.BytesIO()
for i in range(4):
    print(h.write(bytes([65 + i]) * 300000), end=' ')
v = h.getvalue()
print(len(v), v[299999:300001], v[-1:], v.count(b'D'))
# writes into a stream built on initial bytes (detaches the shared value)
init = b'hello world'
g = io.BytesIO(init)
g.seek(6)
print(g.write(b'there'), g.getvalue(), init)
g.seek(0)
print(g.write(b'J'), g.getvalue(), g.read())
# fresh stream: the first write's bytes are the value
first = b'first message'
k = io.BytesIO()
print(k.write(first), k.getvalue(), k.write(b'+'), k.getvalue(), first)
# bytes subclasses, bytearray, memoryview and array sources
m = io.BytesIO()
print(m.write(Raw(b'sub')), m.write(bytearray(b'ba')), m.write(memoryview(b'mv')))
print(m.write(array.array('h', [1, 2])), m.getvalue())
held = bytearray(b'held')
with memoryview(held) as hv:
    print(m.write(bytearray()), m.write(held), m.write(hv[1:3]), m.getvalue()[-6:])
for bad in ('str', 3, None):
    try:
        m.write(bad)
    except TypeError as e:
        print('TypeError', e)
# __sizeof__ follows the simulated allocation
for sizes in ([10], [10, 1], [2], [2, 1], [16, 16, 16], [100], [3, 0, 4]):
    t = io.BytesIO()
    for n in sizes:
        t.write(b'a' * n)
    print(sizes, t.__sizeof__() - io.BytesIO().__sizeof__())
