# tier: 5
# features: type_params, pep695, pep696
# expect: stdout
def value():
 print('default')
 return str
def f[T = value()](): pass
p = f.__type_params__[0]
print('defined', p.has_default())
print(p.__default__ is str)
print(p.__default__ is str)
