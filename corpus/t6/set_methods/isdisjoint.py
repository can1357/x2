# tier: 6
# features: set_methods, set, frozenset, isdisjoint
# expect: stdout
for cls in [set, frozenset]:
    for a in [cls(), cls([1, 2])]:
        for b in [[], [2, 2], [3], [1, 2, 3]]:
            print(a.isdisjoint(b))
