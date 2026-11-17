# tier: 6
# features: asyncio
# expect: stdout
# The native Task: names, cancellation, eager start, errors.
import asyncio


async def leaf(value):
    await asyncio.sleep(0)
    return value * 2


async def failing():
    await asyncio.sleep(0)
    raise ValueError("boom")


async def sleeper():
    try:
        await asyncio.sleep(10)
    except asyncio.CancelledError as error:
        print("cancelled with", error.args)
        raise


async def main():
    loop = asyncio.get_running_loop()
    task = asyncio.create_task(sleeper(), name="sleepy")
    await asyncio.sleep(0)
    print(task.get_name(), task.done(), task in asyncio.all_tasks(), task.cancelling())
    print(task.cancel("stop"), task.cancelling(), task.cancel(), task.cancelling())
    try:
        await task
    except asyncio.CancelledError as error:
        print("task cancelled", error.args, task.cancelled(), task.uncancel())
    named = asyncio.create_task(leaf(3))
    print(named.get_name().startswith("Task-"), await named)
    named.set_name(7)
    print(repr(named.get_name()), repr(named)[:30])
    try:
        await asyncio.create_task(failing())
    except ValueError as error:
        print("ValueError", error)
    eager = asyncio.Task(leaf(5), loop=loop, eager_start=True)
    print(eager.done(), await eager)
    loop.set_task_factory(asyncio.eager_task_factory)
    quick = asyncio.create_task(asyncio.sleep(0, "now"))
    print(quick.done(), await quick)
    loop.set_task_factory(None)
    for method in (named.set_result, named.set_exception):
        try:
            method(None)
        except RuntimeError as error:
            print("RuntimeError", error)


asyncio.run(main())
