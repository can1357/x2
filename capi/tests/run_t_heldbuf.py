import array
import gc
import sys
import threading

sys.path.insert(0, sys.argv[1])
import t_heldbuf as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


# A bytearray refuses to resize while C holds a view, and resizes again once it is released.
data = bytearray(b"abc")
items = [data]
mapping = {0: data}
initial_count = sys.getrefcount(data)
assert m.borrow_first(items)
assert sys.getrefcount(data) == initial_count
assert m.borrow_first(mapping)
assert sys.getrefcount(data) == initial_count
first = m.get(data, True)
assert sys.getrefcount(data) == initial_count + 1
show("describe", lambda: m.describe(first))
show("append while held", lambda: data.append(100))
show("extend while held", lambda: data.extend(b"xy"))
show("clear while held", lambda: data.clear())
show("iadd while held", lambda: data.__iadd__(b"zz"))
show("slice resize while held", lambda: data.__setitem__(slice(0, 1), b"qq"))
show("same-size slice while held", lambda: data.__setitem__(slice(0, 1), b"a"))
m.poke(first, ord("A"))
show("written", lambda: bytes(data))
second = m.get(data, False)
gc.collect()
assert sys.getrefcount(data) == initial_count + 2
show("two views", lambda: (m.read(first), m.read(second)))
m.release(first)
assert sys.getrefcount(data) == initial_count + 1
show("append with one view left", lambda: data.append(100))
m.release(second)
assert sys.getrefcount(data) == initial_count
data.append(100)
show("append after both released", lambda: bytes(data))

del items, mapping

# The exporter stays alive while only the view references it.
held = m.get(bytes(range(65, 75)), False)
gc.collect()
show("after collect", lambda: m.read(held))
m.release(held)

# Views released out of order.
blob = bytearray(b"0123456789")
slots = [m.get(blob, False) for _ in range(4)]
for slot in (slots[2], slots[0], slots[3]):
    m.release(slot)
show("one left", lambda: (m.read(slots[1]), blob.pop()))
m.release(slots[1])
show("none left", lambda: (blob.pop(), bytes(blob)))

# A memoryview exporter cannot be released while C holds a view of it.
source = bytearray(b"viewed")
view = memoryview(source)
slot = m.get(view, True)
show("memoryview describe", lambda: m.describe(slot))
show("memoryview release while held", lambda: view.release())
show("source resize while held", lambda: source.append(1))
m.release(slot)
view.release()
source.append(33)
show("after release", lambda: bytes(source))

# Independent C acquisitions and a shared memoryview acquisition pin the same array.
numbers = array.array("i", [1, 2, 3])
first = m.get(numbers, False)
second = m.get(numbers, True)
show("array describe", lambda: m.describe(first)[:5])
show("array resize while held", lambda: numbers.append(4))
m.release(second)
show("array resize with one C view left", lambda: numbers.append(4))
with memoryview(numbers) as view, view[1:] as tail:
    view.release()
    m.release(first)
    show("array resize with memoryview slice left", lambda: numbers.append(4))
    show("array memoryview slice", lambda: (tail.shape, tail.strides, tail.tolist()))
numbers.append(4)
show("array after", lambda: numbers.tolist())
slot = m.get(numbers, False)
del numbers
gc.collect()
show("array rooted by C", lambda: m.describe(slot)[:5])
m.release(slot)
show("bytes writable", lambda: m.get(b"ro", True))


# Python buffer overrides still win on subclasses; a release callback can acquire
# another C view of the exact array whose storage the override shares.
class ExportingArray(array.array):
    def __buffer__(self, flags):
        return memoryview(self.source)

    def __release_buffer__(self, view):
        self.held = m.get(self.source, True)
        view.release()


exporter = ExportingArray("i", [10])
exporter.source = array.array("B", [65, 66])
slot = m.get(exporter, False)
show("array subclass override", lambda: m.describe(slot)[:5])
m.release(slot)
show("array acquired in release", lambda: m.read(exporter.held))
show("reentrant view pins array", lambda: exporter.source.append(67))
m.release(exporter.held)
exporter.source.append(67)
show("reentrant view unpins array", lambda: exporter.source.tobytes())


# A Python exporter's __release_buffer__ runs at PyBuffer_Release.
class Exporter:
    def __init__(self):
        self.data = bytearray(b"python")

    def __buffer__(self, flags):
        print("  __buffer__")
        return memoryview(self.data)

    def __release_buffer__(self, view):
        print("  __release_buffer__")
        view.release()


exporter = Exporter()
slot = m.get(exporter, False)
show("python exporter", lambda: m.read(slot))
del exporter
gc.collect()
show("python exporter after collect", lambda: m.read(slot))
m.release(slot)
print("released")

# Released by another thread holding the GIL.
shared = bytearray(b"thread")
slot = m.get(shared, False)
worker = threading.Thread(target=m.release, args=(slot,))
worker.start()
worker.join()
shared.append(33)
show("released by another thread", lambda: bytes(shared))
