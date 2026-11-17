# tier: 6
# features: py315, bytes_methods, bytearray
# expect: stdout
# bytearray.take_bytes(n) removes and returns a prefix (new in 3.15).
buf = bytearray(b"hello world")
print(buf.take_bytes(5), buf)
print(buf.take_bytes(-2), buf)
print(buf.take_bytes(), buf)
print(buf.take_bytes(), buf.take_bytes(0), buf)
buf = bytearray(b"abcdef")
print(buf.take_bytes(None), buf)
buf = bytearray(range(10))
print(buf.take_bytes(3), list(buf), type(buf.take_bytes(1)).__name__)
for bad in (11, -11, 1.5, "1"):
    b = bytearray(b"0123456789")
    try:
        print(b.take_bytes(bad), b)
    except (IndexError, TypeError, ValueError) as exc:
        print(repr(bad), type(exc).__name__, exc)
b = bytearray(b"xyz")
view = memoryview(b)
try:
    b.take_bytes(1)
except BufferError as exc:
    print("BufferError", exc)
view.release()
print(b.take_bytes(1), b)
class Sub(bytearray):
    pass
s = Sub(b"subclass")
print(type(s.take_bytes(3)).__name__, s, type(s).__name__)
