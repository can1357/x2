# tier: 4
# features: asyncio, futures, await, jit
# expect: stdout
import asyncio
async def done_futures(loop, n):
    f = loop.create_future()
    f.set_result(2)
    s = 0
    for i in range(n):
        s += await f
    return s
async def fresh_futures(loop, n):
    s = 0
    for i in range(n):
        f = loop.create_future()
        if i % 50 == 49:
            loop.call_soon(f.set_result, i)
        else:
            f.set_result(i)
        s += await f
    return s
async def failing(loop, n):
    caught = 0
    for i in range(n):
        f = loop.create_future()
        if i % 10 == 3:
            f.set_exception(KeyError(i))
        elif i % 10 == 7:
            f.cancel()
        else:
            f.set_result(i)
        try:
            caught += await f
        except KeyError as e:
            caught -= e.args[0]
        except asyncio.CancelledError:
            caught += 1000
    return caught
async def tasks(n):
    async def leaf(i):
        return i * 2
    s = 0
    for i in range(n):
        t = asyncio.ensure_future(leaf(i))
        s += await t
        s += await t
    return s
async def main():
    loop = asyncio.get_running_loop()
    for n in (1, 30, 3000):
        print(n, await done_futures(loop, n), await fresh_futures(loop, n),
              await failing(loop, n), await tasks(min(n, 300)))
    f = loop.create_future()
    f.set_result(5)
    it = f.__await__()
    for _ in range(2):
        print('again', [x for x in it], repr(f.result()))
asyncio.run(main())
