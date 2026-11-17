# tier: 1
# features: builtins, list, tuple, dict, errors
# expect: stdout
for ctor, args in [(list, (1, 2)), (tuple, (1, 2)), (list, (5,)), (dict, (1,)), (dict, ([1],)),
                   (dict, ([(1, 2, 3)],)), (set, (1, 2)), (frozenset, (None,)), (dict, ({}, {}))]:
    try:
        print(ctor.__name__, ctor(*args))
    except (TypeError, ValueError) as error:
        print(ctor.__name__, type(error).__name__ + ":", error)
print(dict([("a", 1)], b=2), list("ab"), tuple(range(2)), dict.fromkeys("ab", 0))
try:
    list(x=1)
except TypeError as error:
    print("TypeError:", error)
