# tier: 6
# features: itertools
# expect: stdout
from itertools import chain
def source():
    print('entered')
    yield [1, 2]
    print('second')
    yield []
    yield [3]
it = chain.from_iterable(source())
print('created')
print(next(it))
print(list(it), list(chain([], [4], [])))
