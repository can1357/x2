# tier: 4
# features: py315, async_comprehension, unpacking
# expect: stdout
# Starred and dict-unpacking async comprehensions (PEP 798) on a tiny loop.
def run(coro):
    try:
        while True:
            coro.send(None)
    except StopIteration as stop:
        return stop.value
async def chunks():
    for chunk in ([1, 2], [], (3,), "ab"):
        yield chunk
async def maps():
    for m in ({"a": 1}, {"b": 2, "a": 3}):
        yield m
async def main():
    print([*c async for c in chunks()])
    print(sorted({*c async for c in chunks() if c}, key=str))
    print({**m async for m in maps()})
    gen = (*c async for c in chunks())
    print(type(gen).__name__, [x async for x in gen])
    async def doubled(c):
        return [v for v in c for _ in range(2)]
    print([*(await doubled(c)) for c in ([1], [2, 3])])
    print([*(await doubled(c)) async for c in chunks() if len(c) == 1])
    print([*c for c in [[x async for x in chunks()][0]]])
    return "done"
print(run(main()))
