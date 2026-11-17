# tier: 4
# features: async_gen, asend, pep479, traceback
# expect: stdout
import traceback
def run(c):
    try:
        while True:
            print('suspend', c.send(None))
    except StopIteration as e:
        return e.value
async def boom(kind):
    yield 1
    if kind == 'value':
        raise ValueError('bad')
    if kind == 'sai':
        raise StopAsyncIteration
    if kind == 'si':
        raise StopIteration(7)
    if kind == 'exit':
        raise GeneratorExit
    yield 2
async def consume(kind):
    ag = boom(kind)
    try:
        async for v in ag:
            print(kind, 'item', v)
    except BaseException as e:
        print(kind, 'caught', type(e).__name__, repr(e.__cause__))
        print([(f.name, f.lineno) for f in traceback.extract_tb(e.__traceback__)])
    try:
        print(kind, 'next', await ag.__anext__())
    except StopAsyncIteration:
        print(kind, 'closed')
    try:
        await ag.aclose()
        print(kind, 'aclose ok')
    except BaseException as e:
        print(kind, 'aclose', type(e).__name__)
for kind in ['value', 'sai', 'si', 'exit', 'none']:
    run(consume(kind))
async def nested():
    async def inner():
        yield 1
        1 / 0
    try:
        return [x async for x in inner()]
    except ZeroDivisionError:
        return traceback.format_exc().count('\n')
print('lines', run(nested()))
