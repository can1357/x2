# tier: 6
# features: functools
# expect: stdout
from functools import lru_cache
@lru_cache(maxsize=2)
def f(x):
    print('compute', x)
    return x * 2
for x in [1, 2, 1, 3, 2]:
    print(f(x))
print(tuple(f.cache_info()))
f.cache_clear()
print(tuple(f.cache_info()))
