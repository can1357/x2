# tier: 4
# features: asyncio, futures, await, jit
# expect: stdout
# `await` of done futures in hot loops, each result kept in a local: read by a later
# iteration or branch, accumulated, or not read at all, of several types.
import asyncio
def done(loop, value):
    f = loop.create_future()
    f.set_result(value)
    return f
async def kept(loop, n):
    f, g, h, k, m = (done(loop, v) for v in (3, 'ab', None, [1], 2.5))
    count = 0
    total = 0.0
    last = None
    for i in range(n):
        x = await f
        count += 1
        y = await g
        z = await h
        w = await k
        total += await m
        if i == n - 1:
            last = (x, y, z, w)
    return count, total, last
async def unread(loop, n):
    f = done(loop, 7)
    count = 0
    for i in range(n):
        x = await f
        count += 2
    return count, x
async def summed(loop, n):
    f = done(loop, 4)
    s = 0
    for i in range(n):
        s += await f
        s = s + await f
    return s
async def main():
    loop = asyncio.get_running_loop()
    for n in (1, 30, 3000):
        print(n, await kept(loop, n), await unread(loop, n), await summed(loop, n))
asyncio.run(main())
