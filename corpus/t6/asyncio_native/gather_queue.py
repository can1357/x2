# tier: 6
# features: asyncio
# expect: stdout
# gather, queues, wait_for and TaskGroup over the native Future and Task.
import asyncio


async def leaf(value):
    await asyncio.sleep(0)
    return value * 2


async def failing():
    await asyncio.sleep(0)
    raise ValueError("boom")


async def main():
    print(await asyncio.gather(*[leaf(i) for i in range(5)]))
    results = await asyncio.gather(failing(), leaf(1), return_exceptions=True)
    print([type(r).__name__ for r in results])
    queue = asyncio.Queue()

    async def producer():
        for i in range(3):
            await queue.put(i)
        await queue.put(None)

    async def consumer():
        seen = []
        while (item := await queue.get()) is not None:
            seen.append(item)
        return seen

    print(await asyncio.gather(consumer(), producer()))
    try:
        await asyncio.wait_for(asyncio.sleep(1), 0.01)
    except TimeoutError:
        print("TimeoutError")
    async with asyncio.TaskGroup() as group:
        tasks = [group.create_task(leaf(i)) for i in range(3)]
    print([t.result() for t in tasks])
    try:
        async with asyncio.TaskGroup() as group:
            group.create_task(failing())
            group.create_task(asyncio.sleep(1))
    except ExceptionGroup as error:
        print("ExceptionGroup", [type(e).__name__ for e in error.exceptions])


asyncio.run(main())
