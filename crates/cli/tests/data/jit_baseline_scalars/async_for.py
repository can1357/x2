# RUN: --jit=off --baseline=always --jit-dump=trace -S %s
# STDOUT: async_for.py.out

import sys
started = []
sys.set_asyncgen_hooks(firstiter=lambda g: started.append(g))
class Pause:
    def __await__(self):
        yield 'paused'
async def source():
    for i in range(64):
        if i == 50:
            await Pause()
        yield i
async def consume(g):
    total = 0
    async for value in g:
        total += value
    return total
for _ in range(32):
    g = source()
    consumer = consume(g)
    assert consumer.send(None) == 'paused' and g.ag_running
    try:
        g.__anext__().send(None)
    except RuntimeError:
        pass
    else:
        raise AssertionError('generator was not busy')
    try:
        consumer.send(None)
    except StopIteration as stop:
        assert stop.value == 2016
    else:
        raise AssertionError('generator did not exhaust')
    assert not g.ag_running
print(len(started))
