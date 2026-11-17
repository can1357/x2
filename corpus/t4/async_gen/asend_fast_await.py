# tier: 4
# features: async_gen, asend, athrow, async_for
# expect: stdout
class Pause:
    def __init__(self, v):
        self.v = v
    def __await__(self):
        r = yield self.v
        print('resumed with', r)
        return r
async def g():
    a = await Pause('p1')
    yield ('item', a)
    try:
        b = await Pause('p2')
    except KeyError as e:
        print('agen caught', repr(e))
        b = 'kb'
    yield ('item', b)
    c = await Pause('p3')
    print('c', c)
async def main():
    out = []
    async for x in g():
        out.append(x)
        print('body', x)
    return out
c = main()
print('s', c.send(None))
print('s', c.send('A'))
print('s', c.throw(KeyError('k')))
try:
    c.send('C')
except StopIteration as e:
    print('result', e.value)
async def outer():
    it = g()
    print(await it.__anext__())
    nxt = it.__anext__()
    print('cr_await', type(c2.cr_await).__name__)
    return await nxt
c2 = outer()
print('t', c2.send(None))
print('t', c2.send('B'))
print('t', type(c2.cr_await).__name__)
c2.close()
print('closed', c2.cr_await)
