# tier: 5
# features: type_params, pep695, pep696
# expect: stdout
class Outer[T]:
 def method[U](self): return T, U
t = Outer.__type_params__[0]
u = Outer.method.__type_params__[0]
a, b = Outer().method()
print(a is t, b is u, t.__name__, u.__name__)
