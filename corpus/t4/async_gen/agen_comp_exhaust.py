# tier: 4
# features: async, async_generators, comprehensions, jit
# expect: stdout
# Async comprehensions over async generators that await futures, in a hot loop: the
# generators' exhaustion (StopAsyncIteration made and caught inside the trace) allocates
# while the comprehension's list and the consumer's callee are live registers.
import asyncio
lp = asyncio.new_event_loop()
def done(v, how=0):
    f = lp.create_future()
    if how == 1:
        f.set_exception(KeyError(v))
    elif how == 2:
        f.cancel()
    else:
        f.set_result(v)
    return f
async def src(n, f):
    for j in range(n):
        v = await f
        if j % 3 == 2:
            await asyncio.sleep(0)
        try:
            got = yield v + j
        except ValueError as e:
            yield -len(e.args)
        if got is not None:
            yield got * 2
async def body(n):
    t = 0
    shared = done(1)
    for i in range(n):
        t += await anext(src(i % 3, shared), -1)
        t += max([v async for v in src(3, done(i)) if v % 2], default=0)
        try:
            t += await done(i, i % 3)
        except KeyError as e:
            t -= e.args[0]
        except asyncio.CancelledError:
            pass
        t += sum([v async for v in src(i % 4, done(i))])
    return t
for n in (3, 33, 300):
    print(n, lp.run_until_complete(body(n)))
lp.close()
