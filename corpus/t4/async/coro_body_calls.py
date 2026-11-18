# tier: 4
# features: async, coroutines, jit
# expect: stdout
# Coroutine bodies that call methods in hot loops (ADR 0117): a queue's put/get awaited per
# item, an async context manager whose __aexit__ calls a method, values changing type
# mid-run, driven by send() and by asyncio.
import asyncio
class Q:
    def __init__(self):
        self.items = []
        self.max = 5
    def full(self):
        return len(self.items) >= self.max
    def put_nowait(self, x):
        if self.full():
            raise OverflowError(x)
        self.items.append(x)
    def get_nowait(self):
        return self.items.pop()
    async def put(self, x):
        while self.full():
            self.items.pop(0)
        return self.put_nowait(x)
    async def get(self):
        return self.get_nowait()
async def worker(q, n):
    s = 0
    for i in range(n):
        await q.put(i if i % 101 else float(i))
        s += await q.get()
    return s
class Lock:
    def __init__(self):
        self.locked = False
        self.count = 0
    def release(self):
        if not self.locked:
            raise RuntimeError('not held')
        self.locked = False
    async def __aenter__(self):
        self.locked = True
        self.count += 1
    async def __aexit__(self, *exc):
        self.release()
        return False
async def locked_sum(n):
    lock = Lock()
    s = 0
    for i in range(n):
        async with lock:
            s += i if i % 307 else 0.5
    return s, lock.count, lock.locked
def drive(c):
    try:
        while True:
            c.send(None)
    except StopIteration as e:
        return e.value
print(drive(worker(Q(), 3000)), drive(locked_sum(3000)))
print(asyncio.run(worker(Q(), 2000)), asyncio.run(locked_sum(2000)))
