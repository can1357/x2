# tier: 1
# features: lists, dicts, indexing
# expect: stdout
grid = [[0] * 3 for _ in range(3)]
grid[1][2] = 5
grid[-1][-1] += 7
print(grid)
alias = [[0] * 2] * 2
alias[0][0] = 1
print(alias)
d = {"a": {"b": [1, {"c": 2}]}}
d["a"]["b"][1]["c"] *= 10
d["a"].setdefault("x", []).append(3)
print(d)
counts = {}
for ch in "mississippi":
    counts[ch] = counts.get(ch, 0) + 1
print(sorted(counts.items()))
t = ([1], 2)
try:
    t[0] += [3]
except TypeError as error:
    print("TypeError:", error, t)
