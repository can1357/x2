# tier: 1
# features: py315, frozendict, iterators
# expect: stdout
# Iteration order is insertion order and never changes.
fd = frozendict.fromkeys(["z", "y", "x", "w"], 0)
print(list(fd), list(fd.items())[:2])
fd2 = frozendict({**fd, "y": 1})
print(list(fd2), fd2["y"])
# Comprehensions over frozendicts.
print({k: v + 1 for k, v in fd2.items()})
print(frozendict({k: i for i, k in enumerate(fd)}))
# Several iterators are independent.
i1, i2 = iter(fd), iter(fd)
print(next(i1), next(i1), next(i2))
# Iterators over keys, values and items expose length hints.
it = iter(fd.items())
next(it)
print(it.__length_hint__())
print(list(zip(fd, fd.values())))
print(list(enumerate(frozendict(a=1))))
print(sorted(frozendict({3: "c", 1: "a", 2: "b"}).items()))
large = frozendict((i, i * i) for i in range(1000))
print(len(large), large[999], sum(large) == sum(range(1000)), list(large)[-3:])
