# tier: 4
# features: yield_from
# expect: stdout
def a():
    yield 1
    return 2
def b():
    return (yield from a()) + 10
def c():
    yield (yield from b())
print(list(c()))
