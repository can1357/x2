# tier: 4
# features: jit, iterators
# expect: stdout
# `for x in factory(k)` in a hot loop, warmed with `factory = range`, then called with
# other callables: the fused `range` iterator must not outlive the callee it was made for.


def run(factory, n):
    total = 0
    for i in range(n):
        for x in factory(3):
            total += x
    return total


print(run(range, 3000))
print(run(lambda k: [10], 3000))
print(run(lambda k: (5, 6), 3000))
print(run(range, 3000))
