
import asyncio
calls = 0
async def py_coro(v):
    global calls
    calls += 1
    await asyncio.sleep(0.001)
    return v
async def needs_task():
    async with asyncio.timeout(1):
        await asyncio.sleep(0)
        return asyncio.current_task() is not None
def make_future():
    loop = asyncio.get_running_loop()
    f = loop.create_future()
    loop.call_later(0.005, f.set_result, "fut")
    return f
def get_calls():
    return calls
