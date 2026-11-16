# tier: 5
# features: type_params, pep695, pep696
# expect: stdout
type Pair[T] = tuple[T, T]
print(Pair.__name__)
print([p.__name__ for p in Pair.__type_params__])
print(Pair.__value__)
print(Pair[int])
