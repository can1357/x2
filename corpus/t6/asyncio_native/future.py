# tier: 6
# features: asyncio
# expect: stdout
# The native Future: state, callbacks, results, exceptions and subclasses.
import asyncio


class MyFuture(asyncio.Future):
    pass


async def main():
    loop = asyncio.get_running_loop()
    fut = loop.create_future()
    print(fut.done(), fut._state, repr(fut)[:22], fut._asyncio_future_blocking, fut._callbacks)
    fut.add_done_callback(lambda f: print("callback", f.result()))
    fut.add_done_callback(print)
    print(fut.remove_done_callback(print), len(fut._callbacks), fut.get_loop() is loop)
    loop.call_soon(fut.set_result, 42)
    print("awaited", await fut, fut._state, fut.result(), fut.exception())
    try:
        fut.set_result(1)
    except asyncio.InvalidStateError as error:
        print("InvalidStateError", error)
    bad = loop.create_future()
    bad.set_exception(KeyError("k"))
    print(type(bad.exception()).__name__, bad._log_traceback)
    try:
        await bad
    except KeyError as error:
        print("KeyError", error)
    stop = loop.create_future()
    stop.set_exception(StopIteration)
    print(type(stop.exception()).__name__, type(stop.exception().__cause__).__name__)
    gone = loop.create_future()
    print(gone.cancel("why"), gone.cancelled(), gone._cancel_message, gone.cancel())
    try:
        gone.result()
    except asyncio.CancelledError as error:
        print("CancelledError", error.args)
    sub = MyFuture()
    loop.call_soon(sub.set_result, "sub")
    print(await sub, type(sub).__name__, isinstance(sub, asyncio.Future))
    it = iter(loop.create_future())
    print(next(it) is not None, type(it).__name__)


asyncio.run(main())
