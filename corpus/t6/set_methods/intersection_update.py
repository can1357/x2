# tier: 6
# features: set_methods, set, intersection_update
# expect: stdout
a = {1, 2, 3}
print(a.intersection_update([2, 3, 4]), sorted(a))
print(a.intersection_update(a), sorted(a))
