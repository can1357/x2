# RUN: %s
# STDOUT: timeout True
# STDOUT: Error js boom
# STDOUT: (42, 42, 42, [42, 1], [1, 2])
# STDOUT: 42
# STDOUT: True
# STDOUT: 23 14 7

import asyncio, inspect, time
import jsmod

async def main():
    r = await jsmod.jsAsync()
    r2 = await asyncio.create_task(jsmod.jsAsync())
    async with asyncio.TaskGroup() as tg:
        a = tg.create_task(jsmod.jsAsync())
    async def py():
        await asyncio.sleep(0.001)
        return 1
    g = await asyncio.gather(jsmod.jsAsync(), py())
    t0 = time.monotonic()
    try:
        await asyncio.wait_for(jsmod.neverResolves(), 0.05)
    except TimeoutError:
        print("timeout", time.monotonic() - t0 < 0.5)
    try:
        await jsmod.jsThrows()
    except Exception as e:
        print(type(e).__name__, e)
    xs = [x async for x in jsmod.jsGen()]
    return r, r2, a.result(), g, xs

print(asyncio.run(main()))
print(asyncio.run(jsmod.jsAsync()))
print(inspect.iscoroutinefunction(jsmod.jsAsync))
print(asyncio.run(jsmod.add(3)), asyncio.run(jsmod.add(b=4)), asyncio.run(jsmod.add(2, 5, 9)))
