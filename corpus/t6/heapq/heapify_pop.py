# tier: 6
# features: heapq
# expect: stdout
import heapq
h = [3, 1, 2, 1, -1]
heapq.heapify(h)
print([heapq.heappop(h) for _ in range(5)])
try: heapq.heappop(h)
except Exception as e: print(type(e).__name__)
