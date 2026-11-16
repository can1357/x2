# tier: 6
# features: list_methods, list, count
# expect: stdout
print([1, True, 1.0, False].count(1))
print([].count(None))
