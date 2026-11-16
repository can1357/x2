# tier: 6
# features: itertools
# expect: stdout
from itertools import batched, pairwise
print(list(batched(range(5), 2)), list(batched([], 2)))
print(list(pairwise('abcd')), list(pairwise('a')))
for n, strict in [(2, True), (0, False)]:
    try:
        print(list(batched(range(3), n, strict=strict)))
    except Exception as e:
        print(type(e).__name__)
