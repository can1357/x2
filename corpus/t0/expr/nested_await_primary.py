async def compute():
    a = await factory()[index].method()
    b = (await factory()).attribute
    c = await (await factory())
    d = await factory() ** -2
    return a, b, c, d
