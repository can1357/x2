async def expressions():
    a = await source
    b = await factory().attribute[0]
    c = (await factory()) ** 2
    d = await factory() + await other()
    return await (factory())
