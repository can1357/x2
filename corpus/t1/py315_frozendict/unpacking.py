# tier: 1
# features: py315, frozendict, unpacking
# expect: stdout
# frozendict works anywhere a mapping is unpacked.
fd = frozendict(sep="-", end="!\n")
print("a", "b", **fd)
def kw(**kwargs):
    return sorted(kwargs.items())
print(kw(**fd), kw(**fd, x=1))
try:
    kw(**fd, sep="dup")
except TypeError as exc:
    print("TypeError", exc)
print({**fd, "end": "?"}, {"x": 1, **fd})
print(frozendict({**fd}), frozendict(**fd) == fd)
a, b = fd
print(a, b)
*names, = fd.items()
print(names)
print([*fd], (*fd.values(),))
print(dict(**fd), dict(fd, extra=0))
def pos(sep, end):
    return sep + end
print(pos(**fd))
try:
    kw(**frozendict({1: 2}))
except TypeError as exc:
    print("TypeError", exc)
