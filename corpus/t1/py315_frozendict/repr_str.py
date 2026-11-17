# tier: 1
# features: py315, frozendict, repr
# expect: stdout
# repr and str of frozendict wrap the dict repr.
fd = frozendict(a=1, b="two", c=None)
print(fd)
print(repr(fd), str(fd) == repr(fd))
print(frozendict())
print(frozendict({1: frozendict({2: frozendict()})}))
print(frozendict({(1, 2): [3, {"x": frozendict(y=1)}]}))
print(f"{fd!r:>45}|")
print(f"{frozendict(k=1)!s}")
print("%s %r" % (frozendict(p=1), frozendict(q=2)))
print([frozendict(a=1)], (frozendict(),), {"in": frozendict(n=0)})
print(ascii(frozendict({"\u00e9": "\U0001F600"})))
# A frozendict containing a list that refers back to the list.
loop = []
loop.append(frozendict(me=loop))
print(loop)
# A dict containing itself through a frozendict value.
d = {}
d["f"] = frozendict(d=d)
print(d)
