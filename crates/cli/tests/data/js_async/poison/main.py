# RUN: %s
# STDOUT: (42, [1, 2])
# STDOUT: True False
# STDOUT: no running event loop
# STDOUT: True
# STDOUT: ["coroutine 'c' was never awaited"]

import asyncio, builtins, gc, inspect, types, warnings

def snapshot():
    return (dir(types.CoroutineType), dir(types.AsyncGeneratorType), dir(types.GeneratorType),
            dir(asyncio.Future), sorted(vars(builtins)))

before = snapshot()
import jsmod

async def drive():
    return await jsmod.jsAsync(), [x async for x in jsmod.jsGen()]

print(asyncio.run(drive()))
print(before == snapshot(), hasattr(builtins, "Promise"))
try:
    asyncio.get_running_loop()
except RuntimeError as e:
    print(e)

async def c():
    pass

co = c()
print(inspect.iscoroutine(co))
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    del co
    gc.collect()
print([str(w.message) for w in caught])
