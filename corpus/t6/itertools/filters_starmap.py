# tier: 6
# features: itertools
# expect: stdout
from itertools import compress, dropwhile, takewhile, filterfalse, starmap
print(list(compress('abcd', [0, 1, 2])))
print(list(dropwhile(lambda x: x < 3, [1, 3, 2, 4])))
print(list(takewhile(lambda x: x < 3, [1, 3, 2])))
print(list(filterfalse(None, [0, 1, '', 'x', None])))
print(list(starmap(pow, [(2, 3), (3, 2)])), list(starmap(pow, [])))
