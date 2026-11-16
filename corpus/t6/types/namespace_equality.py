# tier: 6
# features: types
# expect: stdout
from types import SimpleNamespace
x = SimpleNamespace(a=1, b=2)
y = SimpleNamespace(b=2, a=1)
print(x, x == y, x == {'a': 1, 'b': 2})
x.c = 3
del x.a
print(x, vars(x))
