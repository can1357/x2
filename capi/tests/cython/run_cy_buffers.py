import array
import sys

sys.path.insert(0, sys.argv[1])
import cy_buffers as m

a = array.array("d", [1.0, 2.5, 3.5])
print(m.total(a), m.scale(a, 2), a.tolist())
b = bytearray(b"az\xff")
print(m.bump(b), b)
try:
    m.bump(b"immutable")
except (TypeError, ValueError, BufferError) as e:
    print(type(e).__name__, e)
try:
    m.total(array.array("i", [1, 2]))
except ValueError as e:
    print("ValueError", e)
mat = m.matrix(2, 3)
print(type(mat).__name__, mat.shape, mat.ndim, mat.itemsize, [list(row) for row in mat])
print(m.transpose_sum(mat))
d = m.new_doubles(4)
print(type(d).__name__, d.typecode, d.tolist(), m.total(d))
g = m.Grid()
mv = memoryview(g)
print(mv.format, mv.shape, mv.strides, mv.ndim, mv.tolist(), g.exports)
mv.release()
with memoryview(g) as outer, outer.cast("B") as raw, raw.cast("d") as flat:
    print(g.exports, m.total(flat))
print(g.exports)
