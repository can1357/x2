# tier: 1
# features: sets, set
# expect: stdout
s = {1, True, 1.0, 2, *[2, 3]}
print(sorted(s), len(s), sorted(set("abaca")))
print(sorted(frozenset([3, 1, 3])))
