# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# ENV: X2_JIT_IR_PICOS=1000000
# STDERR: jit_async_exits/empty.out
# STDOUT: asyncio_context_gc.py.out

import asyncio
import contextvars
import gc
import weakref

value = contextvars.ContextVar('value')

class Marker:
    pass

# Only the thread's default context owns this marker. Do not retain the token
# from set(): that would keep the context itself alive through the collection.
def install():
    marker = Marker()
    value.set(marker)
    return weakref.ref(marker)

outer = install()
child = contextvars.Context()
child.run(gc.collect)  # Native callback, not a Python continuation frame.
assert outer() is not None
assert contextvars.copy_context()[value] is outer()

async def collect_in_task():
    assert value.get(None) is None
    own = install()
    await asyncio.sleep(0)
    gc.collect()
    assert own() is not None
    assert contextvars.copy_context()[value] is own()

loop = asyncio.new_event_loop()
try:
    loop.run_until_complete(loop.create_task(collect_in_task(), context=child))
finally:
    loop.close()
assert outer() is not None
assert contextvars.copy_context()[value] is outer()
print('contexts restored')
