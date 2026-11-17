# tier: 6
# features: array, buffer, unicode
# expect: stdout
from array import array
a = array("i", [1, -1, 256])
raw = a.tobytes()
print(raw, array("i", raw) == a, len(raw) // a.itemsize)
b = array("i")
b.frombytes(raw)
b.byteswap()
print(b.tolist())
m = memoryview(a)
print(m.format, m.itemsize, m.nbytes, m.tolist())
m[0] = 100
print(a[0])
try:
    a.append(5)
except BufferError as error:
    print("BufferError:", error)
m.release()
a.append(5)
w = array("w", "héllo")
with memoryview(w) as view:
    print(w, w.tounicode(), w[1], view.format)
w.fromunicode("!")
print(w.tounicode())
try:
    array("b").tounicode()
except ValueError as error:
    print("ValueError:", error)
