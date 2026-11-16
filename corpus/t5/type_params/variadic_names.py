# tier: 5
# features: type_params, pep695, pep696
# expect: stdout
def f[*Ts, **P](): pass
for p in f.__type_params__:
 print(type(p).__name__, p.__name__)
print(f())
