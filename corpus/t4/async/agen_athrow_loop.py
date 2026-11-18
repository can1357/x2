# tier: 4
# features: async_generators, coroutines, jit
# expect: stdout
# aclose() and athrow() awaited in a hot coroutine loop: on a suspended async generator
# whose finally awaits (the step yields to the driver first), one that catches the thrown
# exception and yields again, an exhausted one, and one never started.
import asyncio
log = []
async def agen(n):
    try:
        for i in range(n):
            yield i
    finally:
        await asyncio.sleep(0)
        log.append(n)
async def catcher():
    while True:
        try:
            yield 1
        except KeyError as e:
            yield e.args[0]
async def main():
    t = 0
    for i in range(400):
        g = agen(i % 4 + 2)
        t += await g.__anext__()
        await g.aclose()
        c = catcher()
        t += await c.__anext__()
        t += await c.athrow(KeyError(i))
        try:
            await c.athrow(ValueError(i))
        except ValueError as e:
            t += e.args[0]
        e = agen(1)
        async for v in e:
            t += v
        await e.aclose()
        await agen(3).aclose()
    return t, len(log), sum(log)
print(asyncio.run(main()))
