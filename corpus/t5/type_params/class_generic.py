# tier: 5
# features: type_params, pep695, pep696
# expect: stdout
class Box[T]:
 parameter = T
 def get(self): return T
p = Box.__type_params__[0]
print(p.__name__, Box.parameter is p, Box().get() is p)
print(Box[int])
