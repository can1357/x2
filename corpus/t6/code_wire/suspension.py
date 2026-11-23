# tier: 6
# features: code
# expect: stdout

from _wire import run_calls


def delegated(count):
    yield 'begin'
    yield from (x * x for x in range(count))
    yield 'end'


async def double(value):
    return value * 2


async def coro(value):
    async def add_one(x):
        return x + 1

    return await add_one(await double(value))


async def agen(count):
    for x in range(count):
        yield await double(x)


run_calls(
    (delegated, (4,), {}, 'generator'),
    (coro, (5,), {}, 'async'),
    (agen, (4,), {}, 'async generator'),
)
