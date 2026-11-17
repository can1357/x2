# tier: 3
# features: with, async, errors
# expect: stdout
class AsyncCtx:
    async def __aenter__(self):
        print("aenter")
        return self
    async def __aexit__(self, kind, value, tb):
        print("aexit", kind.__name__ if kind else None)
        return kind is KeyError

async def main():
    async with AsyncCtx():
        raise KeyError("suppressed")
    try:
        async with AsyncCtx():
            raise ValueError("propagated")
    except ValueError as error:
        print("caught", error)
    try:
        async with object():
            pass
    except TypeError as error:
        print("TypeError:", error)

coro = main()
try:
    coro.send(None)
except StopIteration:
    print("finished")
