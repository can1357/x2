# tier: 6
# features: xxtestfuzz, capi
# expect: stdout
# CPython's _xxtestfuzz module runs its fuzz targets over one input; every target returns 0.
import _xxtestfuzz

print(sorted(n for n in dir(_xxtestfuzz) if not n.startswith("__")))
inputs = [b"", b"1.5", b"-12345678901234567890", b"\xff\xfe\x00x", b'{"a": [1, 2.5, null]}',
          b"(a|b)*c", b"\x00\x00\x00\x08hello world", b"<a><b>t</b></a>", b"x = 1\n"]
for data in inputs:
    print(repr(data), _xxtestfuzz.run(data))
try:
    _xxtestfuzz.run("str")
except TypeError as e:
    print("TypeError", e)
