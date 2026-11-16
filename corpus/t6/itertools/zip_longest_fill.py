# tier: 6
# features: itertools
# expect: stdout
from itertools import zip_longest
print(list(zip_longest('ab', [1], fillvalue='missing')))
print(list(zip_longest()), list(zip_longest([], [])))
def source():
    print('pulled')
    yield 7
it = zip_longest(source(), [1, 2])
print('created')
print(next(it), list(it))
