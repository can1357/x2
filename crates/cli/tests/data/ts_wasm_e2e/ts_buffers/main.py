# RUN: %s
# STDOUT: ../42.out

from ts_bytes import bytes, words, unwrap, readLast, readWord, setFirst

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

owner = bytearray(b"abc")
js_view = unwrap(owner)
borrowed = memoryview(js_view)
borrowed[0] = ord("x")
assert owner == b"xbc"
owner[1] = ord("z")
assert borrowed[1] == ord("z")
print(readLast() + view[0])
