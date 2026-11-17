# tier: 1
# features: iterators, builtins
# expect: stdout
it = iter([1, 2, 3])
print(next(it), list(it), list(it), next(it, "end"))
z = zip([1, 2], [3])
print(list(z), list(z))
e = enumerate("ab")
print(next(e), next(e), next(e, None))
r = reversed([1, 2])
print(list(r), list(r))
m = map(lambda x: 1 / x, [1, 0, 2])
print(next(m))
try:
    next(m)
except ZeroDivisionError as error:
    print("ZeroDivisionError:", error)
print(next(m))
it = iter(range(3))
print(sum(it), sum(it))
