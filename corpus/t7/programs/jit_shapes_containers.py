# tier: 7
# features: jit, loops, dict, set, list
# expect: stdout
# dict, set and list mutation inside hot loops.
counts = {}
for i in range(3000):
    key = i % 37
    counts[key] = counts.get(key, 0) + i
print(len(counts), sum(counts.values()), counts[5])

seen = set()
dupes = 0
for i in range(2500):
    v = (i * 7919) % 1000
    if v in seen:
        dupes += 1
    else:
        seen.add(v)
print(len(seen), dupes, sorted(seen)[:5])

stack = []
for i in range(2000):
    if i % 3 == 2 and stack:
        stack.pop()
    else:
        stack.append(i)
print(len(stack), stack[:4], stack[-1])

grid = [[0] * 30 for _ in range(30)]
for i in range(3000):
    grid[i % 30][(i * 7) % 30] += i
print(sum(map(sum, grid)), grid[3][21])

for k in list(counts):
    if k % 2:
        del counts[k]
print(sorted(counts)[:6], len(counts))

discarded = 0
for i in range(1000):
    if i in seen:
        seen.discard(i)
        discarded += 1
print(discarded, len(seen))
merged = {}
for i in range(600):
    merged.update({i % 13: i, (i * 5) % 17 + 100: -i})
print(sorted(merged.items())[:4], len(merged))
