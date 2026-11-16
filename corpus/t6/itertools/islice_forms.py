# tier: 6
# features: itertools
# expect: stdout
from itertools import islice
print(list(islice(range(8), 3)))
print(list(islice(range(8), 2, None, 2)))
it = iter(range(8))
print(list(islice(it, 4, 2)), next(it))
for args in [(-1,), (0, 4, 0), (0, 4, -1)]:
    try:
        print(list(islice(range(5), *args)))
    except Exception as e:
        print(type(e).__name__)
