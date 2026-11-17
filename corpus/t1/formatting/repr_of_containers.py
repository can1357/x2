# tier: 1
# features: repr, containers
# expect: stdout
nested = [1, "two", (3,), {"k": [None, True]}, 4.0, b"\x00x", bytearray(b"y"), frozenset()]
print(nested)
print(repr("quote's"), repr('dq"'), repr("both'\""), repr("\x7f\u200b\n"), ascii("é😀"))
recursive = [1]
recursive.append(recursive)
print(recursive)
d = {}
d["self"] = d
print(d)
print(repr(range(0)), repr(slice(1, None)), repr(...), repr(NotImplemented), repr(type(None)))
print(str(b"bytes"), str([b"in list"]), repr(1e100), repr(-0.0), repr(10**20 * 1.0))
