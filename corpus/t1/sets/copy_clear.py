# tier: 1
# features: sets, set
# expect: stdout
s = {1, 2}
a = s.copy()
s.clear()
print(sorted(s), sorted(a), s is a)
