# tier: 5
# features: type_params, pep695, pep696
# expect: stdout
def value(x):
 print('constraint', x.__name__)
 return x
def f[T: (value(int), value(str))](): pass
p = f.__type_params__[0]
print('defined')
print(p.__constraints__)
print(p.__constraints__)
