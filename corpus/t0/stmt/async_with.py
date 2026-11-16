async def f():
    async with first() as a, second() as b:
        await use(a, b)
    async with (third() as c,):
        return c
