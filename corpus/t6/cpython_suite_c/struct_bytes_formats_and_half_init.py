# tier: 6
# features: struct, cpython_suite
# expect: stdout
# `struct` caches formats by `str`, so mixing `bytes` and `str` formats raises no
# BytesWarning under -bb; an uninitialized Struct refuses its repr (test_struct).
import struct
import subprocess
import sys

S = struct.Struct.__new__(struct.Struct)
for name, call in [("repr", lambda: repr(S)), ("format", lambda: S.format), ("size", lambda: S.size)]:
    try:
        print(name, call())
    except Exception as exc:
        print(name, type(exc).__name__, exc)
result = subprocess.run(
    [sys.executable, "-bb", "-c",
     'import struct\nstruct.calcsize(b"!d"); struct.calcsize("!d")\n'
     'struct.calcsize(">d"); struct.calcsize(b">d")\nstruct.Struct(b"i"); struct.Struct("i")\n'
     'print(struct.calcsize(b"<h"), struct.calcsize("<h"))'],
    capture_output=True, text=True)
print(result.returncode, result.stdout.strip(), result.stderr.strip()[-80:])
