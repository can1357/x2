# tier: 4
# features: async_gen, asend, athrow, aclose
# expect: stdout
class Pause:
    def __await__(self):
        return (yield 'paused')
def run(c):
    try:
        while True:
            print('suspend', c.send(None))
    except StopIteration as e:
        return e.value
async def selfish():
    for op in ['anext', 'aclose', 'athrow', 'asend']:
        try:
            if op == 'anext':
                await me.__anext__()
            elif op == 'aclose':
                await me.aclose()
            elif op == 'athrow':
                await me.athrow(ValueError('v'))
            else:
                await me.asend(1)
        except RuntimeError as e:
            print(op, 'RuntimeError', e)
        yield op
me = selfish()
async def main():
    print([x async for x in me])
run(main())
async def slow():
    await Pause()
    yield 'one'
    yield 'two'
async def two_consumers():
    ag = slow()
    first = ag.__anext__()
    print('first step', first.send(None))
    try:
        print(await ag.__anext__())
    except RuntimeError as e:
        print('second', e)
    try:
        first.send('go')
    except StopIteration as e:
        print('first done', e.value)
    print('after', await ag.__anext__())
    print('running', ag.ag_running)
run(two_consumers())
