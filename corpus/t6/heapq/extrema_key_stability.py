# tier: 6
# features: heapq
# expect: stdout
from heapq import nlargest, nsmallest
data = ['aa', 'b', 'cc', 'd', 'eee']
print(nlargest(3, data, key=len))
print(nsmallest(3, data, key=len))
