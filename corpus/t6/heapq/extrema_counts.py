# tier: 6
# features: heapq
# expect: stdout
from heapq import nlargest, nsmallest
for n in [-1, 0, 1, 3, 9]:
    print(n, nlargest(n, [3, 1, 3, 2]), nsmallest(n, [3, 1, 3, 2]))
print(nlargest(2, []), nsmallest(2, []))
