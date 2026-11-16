# tier: 5
# features: type_params, pep695, pep696
# expect: stdout
type Pair[T, U = T] = tuple[T, U]
t, u = Pair.__type_params__
print(t.__name__, u.__name__, u.__default__ is t)
print(Pair[int])
