# tier: 4
# features: generators, yield_from, jit
# expect: stdout
# Fresh generators entered and finished inside a hot loop: `yield from` a delegate that
# returns without yielding, `for` over an empty generator, and the finished objects' state.


def finishes(k):
    if k < 0:
        yield k
    return k * 3


def empty(k):
    if k < 0:
        yield k


def outer(n):
    total = 0
    for i in range(n):
        total += yield from finishes(i % 7)
        for item in empty(i):
            total += item
    yield total


print("returns", list(outer(5000)))


def state_after(n):
    gens = []
    for i in range(n):
        g = finishes(i)
        value = yield from g
        gens.append((value, g.gi_running, g.gi_frame, g.gi_suspended))
    yield gens[-1]
    try:
        next(gens and g)
    except StopIteration as stop:
        yield ("again", stop.value)


print("state", list(state_after(3000)))


def mixed(n):
    out = 0
    for i in range(n):
        g = finishes(i)
        if i % 1000 == 999:
            out += next(g, -1)
        else:
            out += yield from g
    yield out


print("mixed", list(mixed(4000)))
