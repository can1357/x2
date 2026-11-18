# tier: 6
# features: py315, ctypes
# expect: stdout
# An audit hook may mutate a pinned source or reject the copy; neither path leaks the export.
import ctypes
import sys

raw = bytearray(b"_abcd!")
address = ctypes.addressof(ctypes.c_char.from_buffer(raw))
window = memoryview(raw)[1:-1].toreadonly()
action = "read"


def audit(event, args):
    if event != "ctypes.cdata/buffer":
        return
    base, size, offset = args
    print("audit", base == address + 1, size, offset)
    try:
        window.release()
    except BufferError:
        print("pinned")
    if action == "reject":
        raise LookupError("audit denied")
    raw[2:4] = b"XY"


sys.addaudithook(audit)
record = (ctypes.c_char * 2).from_buffer_copy(window, 1)
raw[2:4] = b"zz"
print("independent", bytes(record))
action = "reject"
try:
    ctypes.c_char.from_buffer_copy(window)
except LookupError as exc:
    print(exc)
window.release()


class Source:
    def __buffer__(self, flags):
        print("acquired", flags)
        return memoryview(b"123")

    def __release_buffer__(self, view):
        print("released")


class BadOffset:
    def __index__(self):
        print("offset")
        raise ValueError("bad offset")


try:
    ctypes.c_char.from_buffer_copy(Source(), BadOffset())
except ValueError as exc:
    print(exc)
