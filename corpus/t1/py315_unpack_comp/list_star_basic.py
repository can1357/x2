# tier: 1
# features: py315, comprehensions, unpacking, list
# expect: stdout
# PEP 798: a starred element in a list comprehension splices each iterable.
rows = [[1, 2], [], [3], (4, 5), range(6, 8)]
print([*row for row in rows])
print([*row for row in []])
print([*s for s in ["ab", "", "cde"]])
print([*d for d in [{"k": 1, "j": 2}, {"z": 0}]])
print([*range(n) for n in range(4)])
print([*(n, -n) for n in range(1, 4)])
# Equivalent to the nested-loop form.
nested = [[1, [2]], [[3], 4]]
flat = [*x for x in nested]
manual = [y for x in nested for y in x]
print(flat, flat == manual)
# Elements are shared, not copied.
inner = [0]
out = [*pair for pair in [(inner, inner)]]
print(out[0] is inner, out[1] is inner)
# Integer boundaries survive splicing unchanged.
big = [2**46 - 1, 2**46, -2**46, -2**46 - 1]
print([*(v, v + 1) for v in big])
print(len([*"x" * 3 for _ in range(1000)]))
