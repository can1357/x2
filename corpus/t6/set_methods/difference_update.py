# tier: 6
# features: set_methods, set, difference_update
# expect: stdout
a = {1, 2, 3}
print(a.difference_update([2, 3, 4]), sorted(a))
print(a.difference_update(a), sorted(a))
