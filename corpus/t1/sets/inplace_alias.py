# tier: 1
# features: sets, set
# expect: stdout
s = {1, 2}
a = s
s |= {3}
s &= {2, 3}
s ^= {3, 4}
s -= {4}
print(sorted(s), sorted(a), s is a)
