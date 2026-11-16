# tier: 6
# features: itertools
# expect: stdout
from itertools import accumulate
print(list(accumulate([], initial=10)))
print(list(accumulate([2, 3], lambda a, b: a-b, initial=10)))
print(list(accumulate([3, 1, 4], max)))
print(list(accumulate([])))
