async def f(items):
    yield 1
    async for item in items:
        yield await transform(item)
    return
