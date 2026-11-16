# tier: 6
# features: heapq
# expect: stdout
import heapq
h = [2, 4, 3]
for x in [1, 2, 8]: print(heapq.heappushpop(h, x), sorted(h))
h = []
print(heapq.heappushpop(h, 7), h)
