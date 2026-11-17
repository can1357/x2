# tier: 6
# features: asyncio
# expect: stdout
# asyncio binds the _asyncio accelerator: Future, Task and the running-loop functions.
import asyncio
import _asyncio

print(asyncio.Future is _asyncio.Future, asyncio.Task is _asyncio.Task)
print(asyncio.Future.__module__, asyncio.Task.__mro__[1].__name__)
print(asyncio.get_running_loop is _asyncio.get_running_loop, asyncio.current_task is _asyncio.current_task)
print(asyncio.Future.__doc__.splitlines()[0], asyncio.Task.cancel.__text_signature__)
print(asyncio.events._get_running_loop(), asyncio.Future[int], asyncio.Task[str])
try:
    asyncio.get_running_loop()
except RuntimeError as error:
    print("RuntimeError", error)


async def main():
    loop = asyncio.get_running_loop()
    print(loop is asyncio.get_event_loop(), loop is asyncio.events._get_running_loop())
    print(asyncio.current_task().get_name(), asyncio.current_task() in asyncio.all_tasks())
    print(asyncio.current_task(loop) is asyncio.current_task())


asyncio.run(main())
print(asyncio.events._get_running_loop())
f = asyncio.Future.__new__(asyncio.Future)
for probe in (f.done, f.cancelled, f.result, f.get_loop):
    try:
        print(probe())
    except Exception as error:
        print(type(error).__name__, error)
try:
    asyncio.Task(None)
except Exception as error:
    print(type(error).__name__, error)
