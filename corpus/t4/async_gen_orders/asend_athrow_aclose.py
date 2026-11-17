# tier: 4
# features: async_generators, asend, athrow, aclose
# expect: stdout
def run(coro):
    try:
        coro.send(None)
    except StopIteration as stop:
        return stop.value
    raise AssertionError("coroutine suspended")

async def agen():
    try:
        value = yield "first"
        print("got", value)
        try:
            yield "second"
        except KeyError as error:
            print("agen caught", error)
            yield "after athrow"
    finally:
        print("agen finally")

async def main():
    g = agen()
    print(await g.asend(None))
    print(await g.asend("hello"))
    print(await g.athrow(KeyError("k")))
    await g.aclose()
    try:
        await g.asend(None)
    except StopAsyncIteration:
        print("StopAsyncIteration after aclose")

run(main())
