# tier: 6
# features: functools
# expect: stdout
from functools import wraps
def original(x):
    "doc"
    return x + 1
original.extra = 7
@wraps(original)
def wrapper(*args, **kwargs):
    return original(*args, **kwargs)
print(wrapper.__name__, wrapper.__doc__, wrapper.extra)
print(wrapper.__wrapped__ is original, wrapper(2))
