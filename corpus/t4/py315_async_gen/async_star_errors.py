# tier: 4
# features: py315, async_comprehension, unpacking, exceptions
# expect: stdout
# Errors raised while splicing inside async comprehensions.
def run(coro):
    try:
        while True:
            coro.send(None)
    except StopIteration as stop:
        return stop.value
async def items(*values):
    for v in values:
        yield v
async def main():
    async def as_list():
        return [*x async for x in items([1], 2)]
    async def as_set():
        return {*x async for x in items([1], 2)}
    async def as_dict():
        return {**x async for x in items({"a": 1}, [("b", 2)])}
    for label, factory in [("list", as_list), ("set", as_set), ("dict", as_dict)]:
        try:
            print(label, await factory())
        except TypeError as exc:
            print(label, "TypeError", exc)
    async def failing():
        yield [1]
        raise ValueError("source failed")
    async def collect():
        return [*x async for x in failing()]
    try:
        await collect()
    except ValueError as exc:
        print("ValueError", exc)
print(run(main()))
for src in ("[*x async for x in y]", "{**x async for x in y}"):
    try:
        compile(src, "<s>", "eval")
    except SyntaxError as exc:
        print("SyntaxError", exc.msg)
