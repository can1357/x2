# modules: w13_runtime
import asyncio
import contextvars
import gc
import sys
import weakref

sys.path.insert(0, sys.argv[1])
from w13_runtime import before_call_soon

var = contextvars.ContextVar('var')


class Marker:
    pass


def install_marker():
    marker = Marker()
    var.set(marker)
    return weakref.ref(marker)


async def run_task(loop):
    var.set('task')
    # The bare yield asks the loop to reschedule this task before restoring the
    # previous context. In that interval only the saved context owns the marker.
    loop.call_soon = before_call_soon(gc.collect, loop.call_soon)
    await asyncio.sleep(0)
    del loop.call_soon
    assert var.get() == 'task'
    loop.stop()


loop = asyncio.new_event_loop()
marker_ref = install_marker()
try:
    task = loop.create_task(run_task(loop), context=contextvars.Context())
    loop.run_forever()
    task.result()
    assert marker_ref() is not None
    assert var.get() is marker_ref()
finally:
    loop.close()
