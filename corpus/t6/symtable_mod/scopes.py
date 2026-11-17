# tier: 6
# features: symtable
# expect: stdout
from _walk import dump

dump('''
import os, os.path as p
from sys import argv
x = 1
def outer(a, /, b, *args, c, d=2, **kw):
    global x
    y = [i for i in args if i]
    z = {k: v for k, v in kw.items()}
    g = (j for j in y)
    s = {m for m in a}
    def inner():
        nonlocal y
        y = 3
        return a + z + (lambda q, *r: q + b)(1)
    return inner, g, s
class C(object, metaclass=type):
    attr = x
    def method(self):
        return __class__, super().method()
    @staticmethod
    def other(*, k):
        del k
    [w for w in range(3)]
async def coro():
    async with a as b:
        await b
    return [n async for n in b]
for t in range(3): pass
with open(p) as fh: pass
try: pass
except Exception as exc: pass
match x:
    case [h, *rest] | {"k": h, **rest}: pass
    case C(attr=found) as whole: pass
if (walrus := 4): pass
''')
dump("a + b", "eval")
dump("c = d", "single")
