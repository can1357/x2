# tier: 4
# features: async_gen, asyncgen_hooks, async_for
# expect: stdout
import sys
log = []
def firstiter(ag):
    log.append(('first', ag.__name__))
def finalizer(ag):
    log.append(('final', ag.__name__))
    run(ag.aclose())
def run(c):
    try:
        while True:
            c.send(None)
    except StopIteration as e:
        return e.value
async def gen():
    try:
        yield 1
        yield 2
    finally:
        log.append(('finally', 'gen'))
async def partial():
    ag = gen()
    async for v in ag:
        log.append(('item', v))
        break
    return ag
old = sys.get_asyncgen_hooks()
sys.set_asyncgen_hooks(firstiter=firstiter, finalizer=finalizer)
kept = run(partial())
print(log)
run(kept.aclose())
print(log, kept.ag_running)
log.clear()
async def full():
    return [v async for v in gen()]
print(run(full()), log)
sys.set_asyncgen_hooks(*old)
log.clear()
print(run(full()), log)
