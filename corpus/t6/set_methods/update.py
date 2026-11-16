# tier: 6
# features: set_methods, set, update
# expect: stdout
a = {1, 2, 3}
print(a.update([2, 3, 4]), sorted(a))
print(a.update(a), sorted(a))
