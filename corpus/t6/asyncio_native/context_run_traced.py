# tier: 6
# features: contextvars, asyncio, jit
# expect: stdout
# Context.run(*args) of Python functions in hot loops (ADR 0121: CONT_CONTEXT frames):
# a variable set inside, values whose type changes inside the call (exits inside the frame),
# an exception raised inside the run and caught outside, a nested run of another context,
# and asyncio callbacks run by the event loop through Context.run.
import asyncio, contextvars
var = contextvars.ContextVar('var', default=0)
def bump(x):
    var.set(var.get() + x)
    return var.get() * 2
def mixed(x):
    return x + 1 if x % 3 else str(x)
def fails(x):
    if x % 7 == 6:
        raise KeyError(x)
    return x
def nested(ctx, x):
    return ctx.run(*(bump, x)) + var.get()
def loop(n):
    a, b = contextvars.copy_context(), contextvars.copy_context()
    t, kinds, caught = 0, set(), 0
    for i in range(n):
        t += a.run(*(bump, i))
        r = b.run(mixed, *[i])
        kinds.add(type(r).__name__)
        try:
            t += a.run(fails, *(i,))
        except KeyError:
            caught += 1
        t += b.run(*(nested, a, 1))
    return t, sorted(kinds), caught, a[var], b.get(var), var.get()
for n in (5, 100, 2000):
    print(n, loop(n))
async def main(n):
    loop_ = asyncio.get_running_loop()
    fut = loop_.create_future()
    seen = []
    def cb(i):
        seen.append((i, var.get()))
        if i == n - 1:
            fut.set_result(len(seen))
    for i in range(n):
        ctx = contextvars.copy_context()
        ctx.run(var.set, i % 5)
        loop_.call_soon(cb, i, context=ctx)
    total = await fut
    return total, sum(v for _, v in seen), var.get()
print(asyncio.run(main(3000)))
