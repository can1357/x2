import array
import struct
import sys

sys.path.insert(0, sys.argv[1])
import t_buffer as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


g = m.Grid()
view = memoryview(g)
show("memoryview", lambda: (view.format, view.itemsize, view.ndim, view.shape, view.strides,
                            view.readonly, view.nbytes, view.c_contiguous))
show("tolist", lambda: view.tolist())
show("exports while viewed", lambda: g.exports())
view[1, 2] = 99
show("write through view", lambda: (view[1, 2], view.tolist()[1]))
view.release()
show("exports after release", lambda: g.exports())
with memoryview(g) as v2:
    show("bytes", lambda: bytes(v2)[:8])
    # Derived views are released explicitly: x2 releases a C export once every view of it is
    # released or collected, and an unreleased temporary lives until the next collection
    # (ADR 0070).
    with v2.cast("B") as flat:
        show("cast", lambda: flat.tolist()[:8])
show("exports after with", lambda: g.exports())
show("struct", lambda: struct.unpack("6i", memoryview(g).tobytes()))
show("describe FULL_RO", lambda: m.describe(g, m.FULL_RO))
show("describe SIMPLE", lambda: m.describe(g, m.SIMPLE))
ro = m.Grid(True)
show("readonly writable", lambda: m.describe(ro, m.WRITABLE | m.ND))
show("readonly view write", lambda: memoryview(ro).__setitem__((0, 0), 1))
show("describe bytes", lambda: m.describe(b"hello", m.SIMPLE))
show("describe bytes FULL_RO", lambda: m.describe(b"hi", m.FULL_RO))
show("describe bytearray", lambda: m.describe(bytearray(b"xyz"), m.RECORDS_RO))
show("describe memoryview slice", lambda: m.describe(memoryview(b"abcdef")[::2], m.FULL_RO))
show("describe noncontig as C", lambda: m.describe(memoryview(b"abcdef")[::2], m.C_CONTIGUOUS))
arr = array.array("h", [1, -2, 3])
for label, flags in (
    ("SIMPLE", m.SIMPLE),
    ("WRITABLE", m.WRITABLE),
    ("FORMAT", 0x04),  # PyBUF_FORMAT
    ("ND", m.ND),
    ("STRIDES", m.ND | 0x10),  # PyBUF_STRIDES
    ("FULL_RO", m.FULL_RO),
):
    show("describe array " + label, lambda: m.describe(arr, flags))
arr.append(4)
show("describe resized array", lambda: m.describe(arr, m.FULL_RO))
show("describe empty array", lambda: m.describe(array.array("h"), m.FULL_RO))
show("describe complex array", lambda: m.describe(array.array("Zf", [0j]), m.FULL_RO))


class ArraySubclass(array.array):
    pass


show("describe inherited array buffer", lambda: m.describe(ArraySubclass("h", [1]), m.FULL_RO))
data = bytearray(b"....")
show("fill", lambda: (m.fill(data, 65), data))
show("fill bytes", lambda: m.fill(b"abc", 65))
arr = array.array("i", [1, 2])
show("fill array", lambda: (m.fill(arr, 0), arr))
show("check", lambda: (m.check_buffer(b""), m.check_buffer(g), m.check_buffer("s"), m.check_buffer(1)))
show("describe str", lambda: m.describe("text", m.SIMPLE))
mem = m.from_memory()
show("from memory", lambda: (bytes(mem), mem.readonly, mem.obj))
