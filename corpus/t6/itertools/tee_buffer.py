# tier: 6
# features: itertools
# expect: stdout
from itertools import tee
def source():
    for n in range(3):
        print('pull', n)
        yield n
a, b = tee(source())
print(next(a), next(a), next(b))
c, d = tee(b)
print(list(c), list(d), list(a))
print(tee([], 0))
