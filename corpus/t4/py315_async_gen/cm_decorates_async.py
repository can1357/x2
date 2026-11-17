# tier: 4
# features: py315, contextlib, async_gen, coroutines
# expect: stdout
# 3.15: context managers as decorators adapt to async generator functions,
# coroutine functions and generator functions.
import contextlib
def run(coro):
    try:
        while True:
            coro.send(None)
    except StopIteration as stop:
        return stop.value
log = []
@contextlib.contextmanager
def sync_cm():
    log.append("sync enter")
    yield
    log.append("sync exit")
@contextlib.asynccontextmanager
async def async_cm():
    log.append("async enter")
    yield
    log.append("async exit")
@sync_cm()
async def agen():
    for i in range(2):
        log.append(f"agen {i}")
        yield i
@async_cm()
async def coro(x):
    log.append("coro body")
    return x + 1
@async_cm()
def gen_under_async():
    yield "g1"
    yield "g2"
@async_cm()
def plain_under_async():
    log.append("plain body")
    return "p"
async def main():
    print([v async for v in agen()], log)
    log.clear()
    print(await coro(1), log)
    log.clear()
    print([v async for v in gen_under_async()], log)
    log.clear()
    print(await plain_under_async(), log)
run(main())
import inspect
print(inspect.isasyncgenfunction(agen), inspect.iscoroutinefunction(coro))
print(inspect.isasyncgenfunction(gen_under_async), inspect.iscoroutinefunction(plain_under_async))
