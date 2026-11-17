# tier: 4
# features: async_generators, aclose, errors
# expect: stdout
def run(coro):
    try:
        coro.send(None)
    except StopIteration as stop:
        return stop.value

async def stubborn():
    try:
        yield 1
    except GeneratorExit:
        print("got GeneratorExit")
        yield 2

async def main():
    g = stubborn()
    print(await g.__anext__())
    try:
        await g.aclose()
    except RuntimeError as error:
        print("RuntimeError:", error)
    try:
        await anext(g)
    except StopAsyncIteration:
        print("exhausted")
    h = stubborn()
    await h.aclose()
    print("aclose before start ok")
    a, b = stubborn(), stubborn()
    x = await anext(a)
    y = await anext(b, "default")
    for gen in (a, b):
        try:
            await gen.aclose()
        except RuntimeError as error:
            print("RuntimeError:", error)
    print(x, y)

run(main())
