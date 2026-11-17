# tier: 4
# features: generators, comprehensions
# expect: stdout
calls = []
def f(x):
    calls.append(x)
    return x * 2

g = (f(x) for x in range(5) if x != 2)
print(calls)
print(next(g), calls)
print(sum(g), calls)
try:
    (1 / 0 for _ in range(1))
    print("lazy body: no error yet")
    gen = (x for x in 1 / 0)
except ZeroDivisionError as error:
    print("outer iterable evaluated eagerly:", error)
nested = ((i, j) for i in range(2) for j in range(i, 2))
print(list(nested))
