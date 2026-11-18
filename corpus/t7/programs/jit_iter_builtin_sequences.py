# tier: 7
# features: program, jit, iterators
# expect: stdout
# `iter(x)` of a list or tuple made fresh in a hot loop, stepped with `next()` until
# `StopIteration`, partly consumed, mutated while iterated, and kept past the loop: the
# trace's fresh sequence iterator must behave as `iter()`'s.
def drain(n):
    total = 0
    for i in range(n):
        it = iter((i % 11, i % 7))
        while True:
            try:
                total += next(it)
            except StopIteration:
                break
    return total


def partial(n):
    kept = []
    total = 0
    for i in range(n):
        it = iter([i, i + 1, i + 2])
        total += next(it)
        if i % 500 == 0:
            kept.append(it)
    return total, [list(it) for it in kept[:3]], len(kept)


def mutated(n):
    total = 0
    for i in range(n):
        items = [i, 1]
        it = iter(items)
        total += next(it)
        items.append(5)
        total += sum(it)
    return total


def exhausted(n):
    count = 0
    for i in range(n):
        it = iter(())
        if next(it, None) is None:
            count += 1
        it = iter([i])
        next(it)
        count += next(it, -1)
    return count


print(drain(3000))
print(partial(3000))
print(mutated(3000))
print(exhausted(3000))
