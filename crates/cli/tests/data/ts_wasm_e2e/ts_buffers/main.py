# RUN: %s

from ts_bytes import bytes, words, unwrap, readLast, readWord, setFirst, publishBytes, transferBytes

wide = memoryview(words)
assert wide.format == "Q", wide.format
assert wide[1] == 2**64 - 1
wide[0] = 42
assert int(readWord()) == 42

view = memoryview(bytes)
assert view.format == "B", view.format
view[3] = 19
assert readLast() == 19
setFirst(23)
assert view[0] == 23
buffer = memoryview(publishBytes())
assert buffer[0] == 23 and buffer[3] == 19
buffer[1] = 45
assert view[1] == 45
buffer.release()
view.release()
moved = memoryview(transferBytes())
assert list(moved) == [23, 45, 0, 19]

owner = bytearray(b"abc")
js_view = unwrap(owner)
borrowed = memoryview(js_view)
borrowed[0] = ord("x")
assert owner == b"xbc"
owner[1] = ord("z")
assert borrowed[1] == ord("z")
# STDOUT: 42
print(moved[3] + moved[0])
