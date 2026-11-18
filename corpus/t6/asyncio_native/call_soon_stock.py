# tier: 6
# features: asyncio
# expect: stdout
# Callbacks the native Task/Future schedule with `loop.call_soon(..., context=...)` on the
# stock loop, on loops overriding `call_soon`, `_call_soon` or `_check_closed`, with
# `events.Handle` replaced, in debug mode, under a profile function, on a closed loop.
import asyncio, asyncio.events as events, sys
seen = []
class Sub(asyncio.SelectorEventLoop):
    def call_soon(self, cb, *args, context=None):
        seen.append('call_soon')
        return super().call_soon(cb, *args, context=context)
class Inner(asyncio.SelectorEventLoop):
    def _call_soon(self, cb, args, context):
        h = super()._call_soon(cb, args, context)
        seen.append(('_call_soon', type(h).__name__, len(args), h._context is not None))
        return h
class Closed(asyncio.SelectorEventLoop):
    _check_closed = lambda self: seen.append('_check_closed')
class MyHandle(events.Handle):
    __slots__ = ()
    def __init__(self, *a, **k):
        seen.append('MyHandle')
        super().__init__(*a, **k)
async def child(i):
    return await asyncio.sleep(0, i)
async def main():
    loop = asyncio.get_running_loop()
    f = loop.create_future()
    f.add_done_callback(lambda fut: seen.append(('done', fut.result())))
    f.set_result(7)
    r = await asyncio.gather(*[child(i) for i in range(5)])
    await asyncio.sleep(0)
    return sum(r), type(loop._ready).__name__
def run(factory, debug=False):
    seen.clear()
    loop = factory()
    loop.set_debug(debug)
    print(factory.__name__, loop.run_until_complete(main()), debug)
    loop.close()
    print(' ', len(seen), sorted(set(map(str, seen)))[:4])
for factory in (asyncio.SelectorEventLoop, Sub, Inner, Closed):
    run(factory)
run(asyncio.SelectorEventLoop, debug=True)
saved, events.Handle = events.Handle, MyHandle
run(asyncio.SelectorEventLoop)
events.Handle = saved
calls = []
sys.setprofile(lambda frame, event, arg: calls.append(frame.f_code.co_name) if event == 'call' else None)
run(asyncio.SelectorEventLoop)
sys.setprofile(None)
print('profiled', calls.count('call_soon') > 0, calls.count('_call_soon') == calls.count('call_soon'))
loop = asyncio.SelectorEventLoop()
fut = loop.create_future()
fut.add_done_callback(print)
loop.close()
try:
    fut.set_result(1)
except RuntimeError as e:
    print('RuntimeError', e)
