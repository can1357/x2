# tier: 2
# features: py315, generic_alias, slice
# expect: stdout
# slice gained __class_getitem__, so slice[...] is a generic alias.
alias = slice[int]
print(alias, type(alias).__name__, alias.__origin__, alias.__args__)
print(slice[int, int, int], slice[int, str, None].__args__)
print(alias(1, 5), alias(1, 5, 2) == slice(1, 5, 2))
print(isinstance(slice(1), slice), list(range(10))[alias(2, 8, 3)])
try:
    isinstance(slice(1), slice[int])
except TypeError as exc:
    print("TypeError", exc)
def f(s: slice[int, int, None]) -> list[int]:
    return list(range(6))[s]
print(f(slice(1, 4)), f.__annotations__)
print(slice[int] == slice[int], slice[int] == slice[str], hash(slice[int]) == hash(slice[int]))
print(slice.__class_getitem__(float))
