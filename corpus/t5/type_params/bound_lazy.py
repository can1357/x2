# tier: 5
# features: type_params, pep695, pep696
# expect: stdout
def bound():
 print('bound')
 return int
def f[T: bound()](): pass
p = f.__type_params__[0]
print(p.__name__)
print(p.__bound__ is int)
print(p.__bound__ is int)
