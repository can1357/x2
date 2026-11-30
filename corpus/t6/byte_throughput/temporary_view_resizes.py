# tier: 6
# features: bytearray, memoryview, array, io, buffer-protocol
# expect: stdout
# Resizes right after temporary views died succeed; a referenced view refuses them.
import array, io
def fill(view):
    view[:2] = b"ab"
    return len(view)

def read_all(size):
    out = bytearray(size)
    got = 0
    while got < size:
        got += fill(memoryview(out)[got:])
        out.resize(got + 4)
        size -= 1
    out.resize(got)
    return out

print(read_all(6))
ops = [
    ("resize", lambda b: b.resize(2)), ("append", lambda b: b.append(1)),
    ("extend", lambda b: b.extend(b"xy")), ("extend-list", lambda b: b.extend([7])),
    ("insert", lambda b: b.insert(0, 9)), ("pop", lambda b: b.pop()),
    ("remove", lambda b: b.remove(0)), ("clear", lambda b: b.clear()),
]
for name, op in ops:
    b = bytearray(4)
    len(memoryview(b)[1:])
    op(b)
    keep = memoryview(b)
    try:
        op(b)
        print(name, "no error", bytes(b))
    except BufferError as e:
        print(name, len(b), "BufferError:", e)
    keep.release()
a = array.array("i", [1, 2, 3])
steps = {"append": lambda: a.append(4), "extend": lambda: a.extend([5]),
         "frombytes": lambda: a.frombytes(bytes(4)), "fromlist": lambda: a.fromlist([6]),
         "insert": lambda: a.insert(0, 7), "pop": lambda: a.pop(),
         "remove": lambda: a.remove(7), "clear": lambda: a.clear()}
for name, step in steps.items():
    len(memoryview(a)[1:])
    step()
    print(name, a.tolist())
s = io.BytesIO(b"0123456789")
len(s.getbuffer()[2:])
print(s.truncate(4), s.getvalue())
len(s.getbuffer()[1:])
s.write(b"zz")
view = s.getbuffer()
try:
    s.truncate(1)
except BufferError as e:
    print("BytesIO", e)
view.release()
len(s.getbuffer())
s.close()
print(s.closed)
