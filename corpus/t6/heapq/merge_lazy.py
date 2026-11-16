# tier: 6
# features: heapq
# expect: stdout
from heapq import merge
def source():
    print('pull')
    yield 1
    yield 3
it = merge(source(), [2, 4])
print('created')
print(next(it), list(it), list(merge()))
