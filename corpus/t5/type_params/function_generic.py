# tier: 5
# features: type_params, pep695, pep696
# expect: stdout
def identity[T](x: T) -> T: return x
print(identity(4))
print([p.__name__ for p in identity.__type_params__])
print(identity.__annotations__['x'] is identity.__type_params__[0])
