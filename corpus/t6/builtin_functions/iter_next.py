# tier: 6
# features: builtin_functions, builtins, iter_next, iter, print, next, list, type
# expect: stdout
it = iter([None, 2])
print(next(it, "end"), next(it), next(it, "end"))
try:
    next(it)
except StopIteration as e:
    print(type(e).__name__)
values = iter([1, 2, 0, 3])
print(list(iter(lambda: next(values), 0)), next(values))
