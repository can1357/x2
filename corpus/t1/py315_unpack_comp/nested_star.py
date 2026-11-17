# tier: 1
# features: py315, comprehensions, unpacking
# expect: stdout
# Starred comprehensions nest and combine with multiple for/if clauses.
grid = [[[1, 2], [3]], [[4], [5, 6]]]
print([*cell for row in grid for cell in row])
print([*[*c for c in row] for row in grid])
print([[*c for c in row] for row in grid])
print([*x for x in [[1, 2], [3, 4]] if len(x) > 1 for _ in range(2)])
print([*(i, j) for i in range(3) for j in range(i)])
# Dict of starred sets.
groups = {"odd": [1, 3, 5, 3], "even": [2, 4, 2]}
print({k: sorted({*[v, v * 10] for v in vs}) for k, vs in groups.items()})
# Dict-unpacking comprehension inside a list comprehension.
print([{**d for d in pair} for pair in [[{"a": 1}, {"b": 2}], [{"a": 3}, {"a": 4}]]])
# Walrus inside a starred comprehension binds in the enclosing scope.
print([*(last := chunk) for chunk in ["xy", "z"]], last)
# Lambdas capture the comprehension variable per iteration.
fs = [*(lambda c=c: c * 2, lambda c=c: c * 3) for c in range(2)]
print([f() for f in fs])
