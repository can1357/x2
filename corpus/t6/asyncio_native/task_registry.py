# tier: 6
# features: asyncio
# expect: stdout
# The native task registry (a weak intrusive list in the tasks): all_tasks while thousands of
# tasks are pending, after some finish, are cancelled or die unreferenced (with allocation
# enough for collections to free them),
# and with tasks of a Task subclass and of another loop in it.
import asyncio
class MyTask(asyncio.Task):
    pass
async def wait(event, i):
    await event.wait()
    return i
async def quick(i):
    return i * 2
def collected_pending(loop):
    # A pending task nothing refers to: created on a loop that never runs it.
    task = loop.create_task(quick(0))
    task.cancel()
    del task
def churn():
    return sum(len([i]) for i in range(100000))
async def main():
    loop = asyncio.get_running_loop()
    other = asyncio.new_event_loop()
    event = asyncio.Event()
    tasks = [asyncio.create_task(wait(event, i)) for i in range(3000)]
    mine = [MyTask(wait(event, i), loop=loop) for i in range(50)]
    print(len(asyncio.all_tasks()), sorted({type(t).__name__ for t in asyncio.all_tasks()}))
    for task in tasks[::3]:
        task.cancel()
    await asyncio.sleep(0)
    print(len(asyncio.all_tasks()), sum(t.cancelled() for t in tasks))
    done = [asyncio.create_task(quick(i)) for i in range(500)]
    print(sum(await asyncio.gather(*done)), len(asyncio.all_tasks()))
    del done
    for i in range(100):
        collected_pending(other)
    churn()
    print(len(asyncio.all_tasks()), len(asyncio.all_tasks(other)))
    event.set()
    results = await asyncio.gather(*[t for t in tasks if not t.cancelled()], *mine)
    print(len(results), sum(results), asyncio.all_tasks() == {asyncio.current_task()})
    other.close()
    tasks = mine = other = None
    churn()
    extra = [asyncio.create_task(quick(i)) for i in range(10)]
    print(len(asyncio.all_tasks()), sum(await asyncio.gather(*extra)), len(asyncio.all_tasks()))
asyncio.run(main())
