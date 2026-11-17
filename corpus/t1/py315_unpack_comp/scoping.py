# tier: 1
# features: py315, comprehensions, unpacking, closures
# expect: stdout
# Starred comprehensions follow ordinary comprehension scoping rules.
x = "global x"
data = [[1, 2], [3]]
print([*x for x in data], x)
def outer():
    k = 10
    return [*(v + k for v in vs) for vs in data]
print(outer())
class Box:
    base = [[7], [8, 9]]
    # The first iterable is evaluated in the class scope.
    flat = [*b for b in base]
print(Box.flat)
def make():
    acc = []
    def inner():
        return [*acc for _ in range(2)]
    acc.extend("ab")
    return inner
print(make()())
# A nested function inside the comprehension sees the loop variable.
print([*(lambda: (row, len(row)))() for row in ["pq", "r"]])
# Shadowing the iterable name inside the comprehension.
y = [[1], [2]]
print([*y for y in y])
# Recursion through a starred comprehension.
def flatten(obj):
    return [*(flatten(o) if isinstance(o, list) else [o]) for o in obj]
print(flatten([1, [2, [3, [4, []]]], 5]))
