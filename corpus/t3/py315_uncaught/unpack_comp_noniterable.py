# tier: 3
# features: py315, comprehensions, unpacking, uncaught
# expect: error: TypeError
# A starred list comprehension over a non-iterable element fails.
rows = [[1, 2], [3], 4]
print([*r for r in rows[:2]])
print([*r for r in rows])
