# tier: 7
# features: py315, async_gen, coroutines, contextlib, frozendict, comprehensions, unpacking
# expect: stdout
# A message-processing pipeline on a hand-written event loop, using async
# starred comprehensions, frozendict messages and context-manager decorators
# applied to async generator functions.
import contextlib
from collections import deque

log = []


class Sleep:
    def __init__(self, ticks):
        self.ticks = ticks

    def __await__(self):
        for _ in range(self.ticks):
            yield


class Loop:
    def __init__(self):
        self.ready = deque()
        self.results = {}

    def spawn(self, name, coro):
        self.ready.append((name, coro))

    def run(self):
        while self.ready:
            name, coro = self.ready.popleft()
            try:
                coro.send(None)
            except StopIteration as stop:
                self.results[name] = stop.value
            else:
                self.ready.append((name, coro))
        return self.results


@contextlib.contextmanager
def stage(name):
    log.append(f"open {name}")
    try:
        yield
    finally:
        log.append(f"close {name}")


@stage("source")
async def source(n, delay):
    for i in range(n):
        await Sleep(delay)
        yield frozendict(id=i, payload=list(range(i)), tags=("even",) if i % 2 == 0 else ())


async def enrich(messages):
    async for msg in messages:
        yield msg | {"size": len(msg["payload"])}


async def consumer(name, n, delay):
    batch = [msg async for msg in enrich(source(n, delay))]
    flat = [*msg["payload"] async for msg in enrich(source(n, delay))]
    tags = {*msg["tags"] async for msg in source(n, delay)}
    merged = {**{f"{name}{m['id']}": m["size"]} async for m in enrich(source(n, delay))}
    return frozendict(name=name, ids=tuple(m["id"] for m in batch), flat=tuple(flat),
                      tags=tuple(sorted(tags)), merged=frozendict(merged))


@contextlib.asynccontextmanager
async def session(name):
    log.append(f"session {name} start")
    yield
    log.append(f"session {name} end")


@session("aggregate")
async def aggregate(results):
    await Sleep(1)
    return frozendict({**{r["name"]: sum(r["flat"])} for r in results})


loop = Loop()
loop.spawn("A", consumer("a", 4, 1))
loop.spawn("B", consumer("b", 3, 2))
results = loop.run()
for name in sorted(results):
    print(name, results[name])
print("opens/closes balanced:", log.count("open source") == log.count("close source"), log.count("open source"))
log.clear()

loop2 = Loop()
loop2.spawn("agg", aggregate([results["A"], results["B"]]))
print(loop2.run()["agg"], log)


async def failing_source():
    yield [1]
    yield 2


async def guarded():
    try:
        return [*x async for x in failing_source()]
    except TypeError as exc:
        return f"TypeError: {exc}"


loop3 = Loop()
loop3.spawn("g", guarded())
print(loop3.run()["g"])
print(hash(results["A"]["merged"]) == hash(frozendict(results["A"]["merged"])))
