# tier: 6
# features: set_methods, set, symmetric_difference_update
# expect: stdout
a = {1, 2, 3}
print(a.symmetric_difference_update([2, 3, 4]), sorted(a))
print(a.symmetric_difference_update(a), sorted(a))
