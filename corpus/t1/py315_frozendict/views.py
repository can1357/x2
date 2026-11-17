# tier: 1
# features: py315, frozendict, dict_views
# expect: stdout
# keys(), values() and items() return the ordinary dict view types.
fd = frozendict(a=1, b=2, c=3)
k, v, i = fd.keys(), fd.values(), fd.items()
print(k, v, i)
print(type(k).__name__, type(v).__name__, type(i).__name__)
print(k.mapping, type(k.mapping).__name__)
print(list(k), list(v), list(i), len(k), len(v), len(i))
print(sorted(k & {"a", "z"}), sorted(k | {"z"}), sorted(k - {"a"}), sorted(k ^ {"a", "q"}))
print(sorted(i & {("a", 1), ("b", 0)}), ("c", 3) in i, ("c", 4) in i)
print(k == {"a", "b", "c"}, k.isdisjoint(["x"]), list(reversed(k)), list(reversed(i)))
print(list(reversed(fd)), list(reversed(v)))
it = iter(fd)
print(next(it), next(it), next(it))
try:
    next(it)
except StopIteration:
    print("StopIteration")
print([x for x in fd], dict(fd), list(fd), tuple(fd.items()))
print(max(fd), min(fd.values()), sum(fd.values()), sorted(fd, reverse=True))
