# tier: 6
# features: asyncio, threading, concurrent.futures
# expect: stdout
# asyncio.to_thread and the loop's default executor run calls on worker threads.
import asyncio
import contextvars
import threading

request = contextvars.ContextVar("request", default="none")


def work(x):
    worker = threading.current_thread() is not threading.main_thread()
    return x * 2, worker, request.get()


def boom():
    raise KeyError("missing")


async def main():
    request.set("r1")
    print(await asyncio.to_thread(work, 21))
    loop = asyncio.get_running_loop()
    print(await loop.run_in_executor(None, work, 5))
    print(await asyncio.gather(*(asyncio.to_thread(work, i) for i in range(6))))
    try:
        await asyncio.to_thread(boom)
    except KeyError as error:
        print("raised", repr(error))
    done, pending = await asyncio.wait(
        [asyncio.ensure_future(asyncio.to_thread(work, i)) for i in range(3)])
    print(sorted(task.result()[0] for task in done), len(pending))


asyncio.run(main())
print("threads left", threading.active_count())
