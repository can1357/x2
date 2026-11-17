# tier: 4
# features: async_generators, async_for, comprehensions
# expect: stdout
def run(coro):
    try:
        coro.send(None)
    except StopIteration as stop:
        return stop.value

async def ticks(n):
    for i in range(n):
        print("tick", i)
        yield i

async def main():
    squares = [x * x async for x in ticks(3)]
    evens = {x async for x in ticks(4) if x % 2 == 0}
    mapping = {x: str(x) async for x in ticks(2)}
    total = 0
    async for x in ticks(3):
        if x == 2:
            break
        total += x
    else:
        print("never")
    return squares, sorted(evens), mapping, total

print(run(main()))
