# tier: 6
# features: asyncio, contextvars, jit
# expect: stdout
# Many short tasks stepped by the event loop (ADR 0121: task steps recorded inline): sleep(0)
# suspensions, values whose type changes inside the coroutine (exits inside its body),
# exceptions and cancellation ending tasks, a context variable set in each task, and results
# gathered in order.
import asyncio, contextvars
var = contextvars.ContextVar('var', default=-1)
async def work(i):
    var.set(i)
    await asyncio.sleep(0)
    x = i * 2 if i % 5 else float(i)
    await asyncio.sleep(0)
    if i % 37 == 36:
        raise ValueError(i)
    return x + (var.get() == i)
async def spin(n):
    t = 0
    for k in range(n):
        await asyncio.sleep(0)
        t += k
    return t
async def main(n):
    results = await asyncio.gather(*[work(i) for i in range(n)], return_exceptions=True)
    errors = sum(isinstance(r, ValueError) for r in results)
    total = sum(r for r in results if not isinstance(r, Exception))
    spinners = [asyncio.create_task(spin(50 + i)) for i in range(20)]
    victim = asyncio.create_task(spin(10**6))
    await asyncio.sleep(0)
    victim.cancel()
    done = await asyncio.gather(*spinners)
    try:
        await victim
    except asyncio.CancelledError:
        cancelled = victim.cancelled()
    async with asyncio.TaskGroup() as tg:
        tasks = [tg.create_task(work(i)) for i in range(1, 36)]
    return errors, total, sum(done), cancelled, sum(t.result() for t in tasks), var.get()
for n in (10, 300, 3000):
    print(n, asyncio.run(main(n)))
