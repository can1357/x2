# tier: 6
# features: bisect
# expect: stdout
from bisect import insort_left
calls = []
def key(x):
    calls.append(x)
    return len(x)
a = ['a', 'ccc']
insort_left(a, 'bb', key=key)
print(a, calls)
