# tier: 2
# features: py315, operators, buffer
# expect: stdout
# In-place operators on builtin numbers report the in-place symbol; float() and int() parse
# any bytes-like object.
import array
cases = ["x = 7.5; x <<= 2", "x = 7; x @= 2", "x = 2.0; x >>= 1", "x = 1.5; x &= 1",
         "x = 1; x ^= 2.5", "x = 3.0; x |= 1", "x = True; x @= 1"]
for source in cases:
    try:
        exec(source)
        print(source, "ok")
    except TypeError as exc:
        print(source, "->", exc)
print(float(memoryview(b"4.5")), float(memoryview(b" 2 ")), float(array.array("b", b"3.25")))
print(float(memoryview(b"1.5")[1:]), int(memoryview(b"45")), int(array.array("b", b"12")))
for value in (memoryview(b"x"), b"\xff"):
    try:
        int(value)
    except ValueError as exc:
        print("ValueError", exc)
try:
    int(memoryview(b"45"), 16)
except TypeError as exc:
    print("TypeError", exc)
try:
    float(object())
except TypeError as exc:
    print("TypeError", exc)
