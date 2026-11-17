# tier: 4
# features: async_gen, asend, async_for
# expect: stdout
def run(c):
    try:
        while True:
            print('suspend', c.send(None))
    except StopIteration as e:
        return e.value
async def g(n):
    for i in range(n):
        got = yield i * 10
        print('got', got, g_obj.ag_running)
    print('end')
g_obj = None
async def main():
    global g_obj
    total = 0
    g_obj = g(4)
    async for v in g_obj:
        total += v
    print('total', total, g_obj.ag_running)
    print('comp', [v + 1 async for v in g(3)])
    h = g(3)
    print('first', await h.asend(None))
    print('second', await h.asend('x'))
    a = h.asend('y')
    print('third', await a)
    try:
        await a
    except RuntimeError as e:
        print('reuse', e)
    try:
        await h.asend(None)
    except StopAsyncIteration as e:
        print('stop', repr(e))
    try:
        await h.__anext__()
    except StopAsyncIteration as e:
        print('stop again', repr(e))
    k = g(2)
    try:
        await k.asend(5)
    except TypeError as e:
        print('type', e)
    print('after type', await k.__anext__())
    async def tup():
        yield (1, 2)
        yield StopIteration(3)
        yield None
    print([repr(x) async for x in tup()])
    return 'done'
print(run(main()))
