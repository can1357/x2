# tier: 6
# features: asyncio, contextvars
# expect: stdout
# Task steps (Context.run of a step or wake-up, ADR 0121): context variables, current_task,
# the frames below a coroutine, a failing task's traceback, cancellation inside and outside a
# step, a wake-up's result, and Context.run inside a coroutine.
import asyncio, contextvars, sys
var = contextvars.ContextVar('var', default='unset')
def frames():
    f, names = sys._getframe(1), []
    while f is not None and len(names) < 4:
        names.append(f.f_code.co_name)
        f = f.f_back
    return names
async def child(i):
    var.set(i)
    await asyncio.sleep(0)
    assert asyncio.current_task().get_name() == f'c{i}'
    return var.get(), frames()[:2]
async def fails():
    await asyncio.sleep(0)
    raise ValueError('boom')
async def sleeper():
    try:
        await asyncio.sleep(10)
    except asyncio.CancelledError:
        return 'cancelled-inside'
async def waits(fut):
    return await fut
def ctx_inside():
    return var.get()
async def main():
    var.set('main')
    tasks = [asyncio.create_task(child(i), name=f'c{i}') for i in range(3)]
    print(await asyncio.gather(*tasks), var.get())
    t = asyncio.create_task(fails())
    await asyncio.sleep(0)
    await asyncio.sleep(0)
    e = t.exception()
    tb, names = e.__traceback__, []
    while tb is not None:
        names.append(tb.tb_frame.f_code.co_name)
        tb = tb.tb_next
    print(type(e).__name__, e, names)
    s = asyncio.create_task(sleeper())
    await asyncio.sleep(0)
    s.cancel()
    print(await s)
    c = asyncio.create_task(sleeper())
    c.cancel()
    try:
        await c
    except asyncio.CancelledError:
        print('cancelled-before', c.cancelled())
    fut = asyncio.get_running_loop().create_future()
    w = asyncio.create_task(waits(fut))
    await asyncio.sleep(0)
    fut.set_result(42)
    print(await w, contextvars.copy_context().run(ctx_inside), asyncio.current_task().get_name())
asyncio.run(main())
