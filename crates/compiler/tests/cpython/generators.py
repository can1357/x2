def gen_send():
    total = 0
    while True:
        value = yield total
        if value is None:
            break
        total += value
    return total


def gen_try():
    try:
        yield 1
    finally:
        print("done")


def genexps(seq, k):
    a = (x + k for x in seq)
    b = (x for x in seq if x for y in x)
    c = (y for x in seq for y in [x * 2])
    return a, b, c


async def coroutine(aw, cm, aiter):
    x = await aw
    async with cm as v:
        x += v
    async for item in aiter:
        x += item
    else:
        x = 0
    return x


async def async_generator(aiter):
    async for item in aiter:
        yield item


async def async_comprehensions(aiter, seq):
    a = [x async for x in aiter]
    b = [await x for x in seq]
    c = (x async for x in aiter)
    return a, b, c


def lambda_generator():
    return lambda: (yield 1)
