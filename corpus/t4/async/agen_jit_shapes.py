# tier: 4
# features: async_gen, async_for, asend, jit
# expect: stdout
import sys
def run(c):
    try:
        while True:
            c.send(None)
    except StopIteration as e:
        return e.value
async def count(k, scale=1):
    for i in range(k):
        yield i * scale
async def acc():
    total = 0
    while True:
        v = yield total
        total += v
async def guarded(k):
    try:
        for i in range(k):
            yield i
    finally:
        seen.append(k)
seen = []
async def fresh(n):
    s = 0
    for j in range(n):
        async for v in count(j % 5, 1 if j % 7 else 2.5):
            s += v
    return s
async def explicit(n):
    g = acc()
    await g.asend(None)
    t = 0
    for i in range(n):
        t = await g.asend(i if i % 9 else i * 1.5)
    return t
async def anext_calls(n):
    t = 0
    for i in range(n):
        g = count(3, i)
        t += await g.__anext__() + await g.__anext__()
    return t
async def early(n):
    t = 0
    for j in range(n):
        g = guarded(4)
        async for v in g:
            if v == j % 3:
                break
            t += v
        await g.aclose()
    return t
for n in (3, 400, 2500):
    print(n, run(fresh(n)), run(explicit(n)), run(anext_calls(n)), run(early(n)), len(seen))
log = []
sys.set_asyncgen_hooks(firstiter=lambda g: log.append('first'), finalizer=lambda g: log.append('fin'))
print(run(fresh(300)), len(log), log.count('fin'))
sys.set_asyncgen_hooks(None, None)
