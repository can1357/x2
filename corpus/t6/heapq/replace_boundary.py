# tier: 6
# features: heapq
# expect: stdout
import heapq
h = [2, 4, 3]
print(heapq.heapreplace(h, 1), sorted(h))
try: heapq.heapreplace([], 1)
except Exception as e: print(type(e).__name__)
