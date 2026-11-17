# tier: 6
# features: marshal, code, closures, generators, async
# expect: stdout
import asyncio
from _codecheck import roundtrip, run, same
SOURCE = '''
def outer(a, /, b=2, *args, c, d=4, **kw):
    """Outer doc."""
    total = a + b + c + d + sum(args) + len(kw)
    def inner(x):
        nonlocal total
        total += x
        return total
    return inner
def gen(n):
    received = yield from range(n)
    return received
def echo():
    value = None
    while True:
        value = yield value
async def agen(n):
    for i in range(n):
        yield i
async def coro():
    return [i async for i in agen(3)], [x async for x in agen(2) if x]
def comprehensions(n):
    return ([i * i for i in range(n)], {i % 3 for i in range(n)},
            {i: str(i) for i in range(n)}, sum(i for i in range(n)))
lam = lambda *a, **k: (a, sorted(k.items()))
def calls():
    return lam(1, *[2], x=3, **{'y': 4}), dict(zip('ab', (1, 2)), c=3), print.__name__
'''
original = compile(SOURCE, 'functions.py', 'exec')
loaded = roundtrip(original)
print(same(original, loaded))
results = []
for code in (original, loaded):
    ns = run(code)
    inner = ns['outer'](1, 2, 3, c=4, e=5)
    echo = ns['echo']()
    next(echo)
    results.append((inner(10), inner(1), inner.__closure__[0].cell_contents,
                    ns['outer'].__doc__, ns['outer'].__defaults__, ns['outer'].__kwdefaults__,
                    list(ns['gen'](3)), echo.send('ping'), asyncio.run(ns['coro']()),
                    ns['comprehensions'](4), ns['calls'](), ns['lam'].__name__,
                    ns['outer'].__qualname__, inner.__qualname__))
print(results[0] == results[1])
for item in results[1]:
    print(item)
function = roundtrip(run(original)['outer'].__code__)
print(function.co_name, function.co_varnames, function.co_cellvars, function.co_consts[0])
