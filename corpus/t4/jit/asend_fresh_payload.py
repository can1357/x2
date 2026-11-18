# tier: 4
# features: jit, async
# expect: stdout
# `await agen.asend(value)` on fresh async generators in a hot loop: `None` starts them,
# and a non-`None` value sent to a just-started async generator raises TypeError.
import asyncio


async def gen():
    yield 1


async def run(values):
    got = 0
    errors = []
    for value in values:
        g = gen()
        try:
            got += await g.asend(value)
        except TypeError as e:
            errors.append(str(e))
    return got, errors


print(asyncio.run(run([None] * 3000 + [1, None, "x"])))
