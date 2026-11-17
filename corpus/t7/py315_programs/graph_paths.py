# tier: 7
# features: py315, frozendict, comprehensions, unpacking, math.integer
# expect: stdout
# Graph algorithms over an immutable adjacency map: BFS, topological order,
# path counting, and grid lattice paths checked with math.integer.comb.
import math.integer
from collections import deque

edges = [("a", "b"), ("a", "c"), ("b", "d"), ("c", "d"), ("d", "e"), ("c", "e"), ("e", "f"), ("g", "f")]
nodes = sorted({*(u, v) for u, v in edges})
graph = frozendict({n: tuple(sorted(v for u, v in edges if u == n)) for n in nodes})
print("nodes:", nodes)
print("graph:", graph)
reverse = frozendict({n: tuple(sorted(u for u, v in edges if v == n)) for n in nodes})
print("reverse:", reverse)
print("all targets:", sorted({*targets for targets in graph.values()}))
print("edge list again:", [*((u, v) for v in graph[u]) for u in nodes] == sorted(edges))


def bfs(start):
    seen, order, queue = {start}, [], deque([start])
    while queue:
        node = queue.popleft()
        order.append(node)
        for nxt in graph[node]:
            if nxt not in seen:
                seen.add(nxt)
                queue.append(nxt)
    return order


print("bfs a:", bfs("a"), "bfs g:", bfs("g"))


def topo():
    indegree = {n: len(reverse[n]) for n in nodes}
    ready = sorted(n for n, d in indegree.items() if d == 0)
    out = []
    while ready:
        node = ready.pop(0)
        out.append(node)
        for nxt in graph[node]:
            indegree[nxt] -= 1
            if indegree[nxt] == 0:
                ready.append(nxt)
                ready.sort()
    return out


order = topo()
print("topological:", order)

counts = {n: 0 for n in nodes}
counts["a"] = 1
for node in order:
    for nxt in graph[node]:
        counts[nxt] += counts[node]
print("paths from a:", frozendict(counts))


def all_paths(src, dst):
    if src == dst:
        return [[dst]]
    return [*([src, *rest] for rest in all_paths(nxt, dst)) for nxt in graph[src]]


paths = all_paths("a", "f")
for p in paths:
    print("  ", "->".join(p))
print(len(paths) == counts["f"])

# Lattice paths in a w x h grid: DP over frozendicts vs binomial coefficient.
def lattice(w, h):
    row = frozendict({x: 1 for x in range(w + 1)})
    for _ in range(h):
        new = {0: 1}
        for x in range(1, w + 1):
            new[x] = new[x - 1] + row[x]
        row = frozendict(new)
    return row[w]


for w, h in [(1, 1), (2, 2), (3, 5), (10, 10), (20, 30)]:
    dp = lattice(w, h)
    print(w, h, dp, dp == math.integer.comb(w + h, w))
print("perm check:", math.integer.perm(len(nodes), 2) == len(nodes) * (len(nodes) - 1))
print("gcd of path counts:", math.integer.gcd(*counts.values()), "lcm:", math.integer.lcm(*(c for c in counts.values() if c)))
print("isqrt of edges squared:", math.integer.isqrt(len(edges) ** 2 + 1))
