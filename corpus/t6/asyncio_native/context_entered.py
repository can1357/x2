# tier: 6
# features: contextvars
# expect: stdout
# Entering an entered Context raises on every path (native Context.run, the frameless
# CALL_EX continuation, task steps, call_soon(context=...)); every exit (an exception, a
# generator suspended inside run) clears the entered flag. The message holds an address.
import asyncio, contextvars
v = contextvars.ContextVar('v', default=0)
c = contextvars.copy_context()
def msg(e):
    s = str(e)
    return s.startswith('cannot enter context: <_contextvars.Context object at ') and s.endswith('> is already entered')
def attempt(f, *args):
    try:
        return f(*args)
    except RuntimeError as e:
        return msg(e)
def boom():
    raise ValueError('x')
def gen():
    v.set(5)
    yield v.get()
    yield v.get()
def nested_call(i):
    return attempt(c.run, c.run, v.get)
def nested_ex(i):
    args = (c.run, v.get)
    return attempt(c.run, *args)
def after_raise(i):
    try:
        c.run(boom)
    except ValueError:
        pass
    return c.run(v.get)
def gen_in_run(i):
    g = gen()
    return c.run(next, g), c.run(next, g), c.run(v.get)
def call_inner(i):
    return c.run(attempt, c.run, v.get)
for f in (nested_call, nested_ex, after_raise, gen_in_run, call_inner):
    print(f.__name__, [f(i) for i in range(300)][-1])
async def task_body():
    return 'task', attempt(c.run, v.get)
async def main():
    loop = asyncio.get_running_loop()
    r = [await loop.create_task(task_body(), context=c) for i in range(200)]
    fut = loop.create_future()
    loop.call_soon(lambda: fut.set_result(('call_soon', attempt(c.run, v.get))), context=c)
    r.append(await fut)
    r.append(c.run(v.get))
    return r[-3:]
print(asyncio.run(main()))
print(c.run(lambda: 'free'))
