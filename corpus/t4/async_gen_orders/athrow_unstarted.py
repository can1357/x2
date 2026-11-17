# tier: 4
# features: async_generators, athrow
# expect: stdout
def run(coro):
    try:
        coro.send(None)
    except StopIteration as stop:
        return stop.value

async def gen():
    print("started")
    yield 1

async def main():
    g = gen()
    try:
        await g.athrow(ValueError("before start"))
    except ValueError as error:
        print("ValueError:", error)
    try:
        await g.asend(None)
    except StopAsyncIteration:
        print("closed by athrow")
    g2 = gen()
    try:
        await g2.asend("not None")
    except TypeError as error:
        print("TypeError:", error)

run(main())
