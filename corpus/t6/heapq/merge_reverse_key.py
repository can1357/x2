# tier: 6
# features: heapq
# expect: stdout
from heapq import merge
print(list(merge(['a', 'cc'], ['b', 'dd'], key=len)))
print(list(merge([5, 3, 1], [4, 3, 0], reverse=True)))
print(list(merge([], [2], [])))
