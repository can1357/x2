# tier: 1
# features: sets, set
# expect: stdout
a = {1, 2, 3}
b = {3, 4}
print(sorted(a | b), sorted(a & b), sorted(a - b), sorted(a ^ b))
print(sorted(a.union([4, 5])), sorted(a.intersection([2, 3, 4])))
