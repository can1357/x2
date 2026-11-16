# tier: 6
# features: functools
# expect: stdout
from functools import singledispatch
@singledispatch
def f(x): return 'base'
@f.register(int)
def _(x): return 'int'
print(f(1), f(True), f('x'))
@f.register(bool)
def _(x): return 'bool'
print(f(True), f(1), f.dispatch(bool) is f.registry[bool])
