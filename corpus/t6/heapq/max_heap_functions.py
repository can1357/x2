# tier: 6
# features: heapq
# expect: stdout
import heapq
h = [1, 4, 2, 4]
heapq.heapify_max(h)
heapq.heappush_max(h, 3)
print(heapq.heappushpop_max(h, 9), sorted(h))
print(heapq.heapreplace_max(h, 0), sorted(h))
print([heapq.heappop_max(h) for _ in range(len(h))])
print(heapq.heappushpop_max([], 7))
for f in [heapq.heappop_max, lambda h: heapq.heapreplace_max(h, 1)]:
    try: f([])
    except Exception as e: print(type(e).__name__)
