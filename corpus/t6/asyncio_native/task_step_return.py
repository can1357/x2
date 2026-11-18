# tier: 6
# features: asyncio
# expect: stdout
# Task steps whose coroutine (with handlers) returns after an earlier step: the result
# reaches the Task, done callbacks run, awaiting tasks resume; asyncio.sleep(0) itself
# returns after its step.
import asyncio, sys
async def work(i):
    try:
        await asyncio.sleep(0)
    finally:
        i += 1
    return i
async def guarded(i):
    try:
        await asyncio.sleep(0)
        if i % 97 == 0:
            raise ValueError(i)
    except ValueError as e:
        return -e.args[0]
    return sys.exception()
async def loop_sleeps(n):
    s = 0
    for i in range(n):
        await asyncio.sleep(0)
        s += i
    return s
async def main():
    r = await asyncio.gather(*[work(i) for i in range(2000)])
    done = []
    tasks = [asyncio.create_task(guarded(i)) for i in range(500)]
    for t in tasks:
        t.add_done_callback(lambda t: done.append(t.result()))
    g = await asyncio.gather(*tasks)
    l = await asyncio.gather(*[loop_sleeps(300) for _ in range(20)])
    return sum(r), sum(x for x in g if x), g.count(None), len(done), sum(l)
print(asyncio.run(main()))
