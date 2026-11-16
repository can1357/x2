# tier: 6
# features: set_methods, set, frozenset, copy
# expect: stdout
s = {1, 2}
t = s.copy()
s.add(3)
print(sorted(s), sorted(t), s is t)
f = frozenset([1, 2])
print(sorted(f.copy()))
