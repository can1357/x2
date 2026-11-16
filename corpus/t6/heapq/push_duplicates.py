# tier: 6
# features: heapq
# expect: stdout
import heapq
h = []
for n in [2, 0, 2, -3, 2**70]: heapq.heappush(h, n)
print([heapq.heappop(h) for _ in range(len(h))])
