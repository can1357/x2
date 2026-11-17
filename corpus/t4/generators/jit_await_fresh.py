# tier: 4
# features: coroutines, jit
# expect: stdout
# `await` of a fresh coroutine that never suspends, in a hot loop of a coroutine driven by
# hand with `send(None)`.


async def plus_one(x):
    return x + 1


async def summing(n):
    total = 0
    for i in range(n):
        total += await plus_one(i)
    return total


def run(coro):
    try:
        coro.send(None)
    except StopIteration as stop:
        return stop.value
    raise AssertionError("suspended")


print("await", run(summing(20000)), run(summing(3)))
