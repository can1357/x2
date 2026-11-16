# tier: 5
# features: type_params, pep695, pep696
# expect: stdout
T = 'global'
def f[T](): return T
print(f() is f.__type_params__[0], T)
