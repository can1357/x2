# tier: 6
# features: functools
# expect: stdout
from functools import cache, lru_cache
@cache
def f(x):
    return x + 1
print(f(3), f(3), tuple(f.cache_info()))
@lru_cache(typed=True)
def g(x):
    return type(x).__name__
print(g(1), g(1.0), g(True), tuple(g.cache_info()))
