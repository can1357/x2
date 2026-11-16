# tier: 6
# features: functools
# expect: stdout
from functools import partial
def f(a, b=0, *, c=0):
    return a, b, c
p = partial(f, 1, c=3)
print(p(2), p(b=5, c=8), p.args, p.keywords)
p.keywords['c'] = 9
print(p())
