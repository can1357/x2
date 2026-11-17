# tier: 4
# features: generators, yield_from, jit
# expect: stdout
# Delegates exhausted inside `yield from` in a hot consumer loop, their return values summed.


def sub(k):
    for i in range(k):
        yield i
    return k * 10


def delegating(n):
    returned = 0
    for k in range(n):
        returned += yield from sub(k % 5)
    yield returned


def run(n):
    total = 0
    last = None
    for value in delegating(n):
        total += value
        last = value
    print("exhaustion", total, last)


run(20_000)
run(3)
