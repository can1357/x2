# tier: 1
# features: comprehensions, generators, scoping
# expect: stdout
squares = [n * n for n in range(8) if n % 3]
print(squares)
grid = [[r * 3 + c for c in range(3)] for r in range(2)]
print(grid, [v for row in grid for v in row if v % 2 == 0])
print({w: len(w) for w in ["aa", "b", "aa", "ccc"]})
print(sorted({c for c in "mississippi"}))
gen = (x * 2 for x in range(4))
print(next(gen), list(gen), list(gen))
total = sum(x for x in range(101))
print(total, any(x > 99 for x in range(101)), all([]))
n = 5
print([n for n in range(3)], n)
print([(i, j) for i in range(3) for j in range(i)])
print([y for x in [[1, 2], [3]] for y in x])
words = ["a", "bb", "ccc"]
print(list(zip(words, map(len, words))), list(enumerate(words, 1)))
print(list(filter(None, [0, 1, "", "x", None, [], [0]])))
print([z := 3, z + 1], z)
