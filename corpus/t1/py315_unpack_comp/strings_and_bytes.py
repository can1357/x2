# tier: 1
# features: py315, comprehensions, unpacking, str, bytes
# expect: stdout
# Splicing strings yields characters; splicing bytes yields integers.
print([*w for w in ["hi", "", "yo"]])
print([*b for b in [b"AB", b"", bytes([0, 255])]])
print(bytes([*b for b in [b"xy", b"z"]]))
print("".join([*w.upper() for w in ["ab", "c"]]))
print([*memoryview(b) for b in [b"\x01\x02"]])
print([*bytearray(b) for b in [b"q"]])
# Non-BMP characters splice as single code points.
s = ["\U0001F600a", "\u00e9"]
print([*w for w in s], len([*w for w in s]))
print([ord(c) for c in [*w for w in s]])
# Splicing reversed and enumerate objects.
print([*reversed(w) for w in ["abc", "de"]])
print([*enumerate(w) for w in ["ab", "c"]])
print([*zip(w, w[1:]) for w in ["abcd"]])
