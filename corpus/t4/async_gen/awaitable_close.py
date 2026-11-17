# tier: 4
# features: async_gen, aclose, athrow, asend, close
# expect: stdout
import sys
def run(c):
    try:
        while True:
            print('  suspend', c.send(None))
    except StopIteration as e:
        return e.value
class Pause:
    def __await__(self):
        return (yield 'p')
async def gen(tag, ignore=False, pause=False):
    try:
        yield 1
        yield 2
    finally:
        print(tag, 'finally', type(sys.exception()).__name__)
        if pause:
            await Pause()
        if ignore:
            yield 'ignored'
def started(tag, **kw):
    g = gen(tag, **kw)
    run(g.__anext__())
    return g
for label, make in [
    ('aclose', lambda g: g.aclose()),
    ('asend', lambda g: g.asend(None)),
    ('anext', lambda g: g.__anext__()),
    ('athrow', lambda g: g.athrow(ValueError('x'))),
]:
    for kw in ({}, {'ignore': True}, {'pause': True}):
        g = started(label + str(sorted(kw)), **kw)
        aw = make(g)
        try:
            print(label, kw, 'close ->', aw.close())
        except BaseException as e:
            print(label, kw, 'close raised', type(e).__name__, e)
        print('   state', g.ag_running, g.ag_frame is None)
        try:
            print('   again', aw.close())
        except BaseException as e:
            print('   again raised', type(e).__name__)
g = gen('fresh')
aw = g.aclose()
print('fresh close', aw.close(), g.ag_frame is None)
aw = gen('fresh2').asend(None)
print('fresh asend close', aw.close())
