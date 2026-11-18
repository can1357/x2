# tier: 6
# features: collections, dict, dunders
# expect: stdout
from collections import Counter, defaultdict
class Meta(type):
    def __call__(cls): return 'meta'
class Made(metaclass=Meta): pass
class Box(list):
    def __init__(self): super().__init__(['box'])
class NoSet(defaultdict):
    def __setitem__(self, k, v): raise RuntimeError('setitem')
class Bad:
    def __hash__(self): return 3
    def __eq__(self, other): raise ValueError('eq')
def probe(d, keys):
    out = []
    for k in keys:
        try:
            out.append(d[k])
        except Exception as e:
            out.append(f'{type(e).__name__}: {e}')
    return out
ints = [i % 50 for i in range(1500)]
for factory in [range, slice, lambda: 1 // 0, Made, Box, NoSet, bool, frozenset, None]:
    d = defaultdict(factory)
    r = probe(d, ints)
    print(r[0] if factory is not NoSet else type(r[0]).__name__, r[-1] == r[0], len(d))
ns = NoSet(int)
print(probe(ns, ints)[-3:], len(ns))
try:
    ns[1] = 2
except RuntimeError as e:
    print(e)
mixed = probe(defaultdict(int), ints + [[], {}, 1.0, True, Bad()])
print(mixed[-5:])
dd = defaultdict(int)
dd[Bad()] = 1
print(probe(dd, [Bad()] * 3 + [5]))
def counter(c, out):
    for i in range(1200):
        k = 'abcdz'[i % 5]
        out.append(c[k])
        if i % 400 == 399:
            c.clear()
        elif i % 7 == 0:
            c[k] += 1
    return out[-6:], sorted(c.items())
def groups(g):
    for i in range(1200):
        g[i % 40].append(i)
        if i % 300 == 299:
            del g[i % 40]
            g.pop(3, None)
    return len(g), sum(map(len, g.values())), 3 in g
print(counter(Counter('abc'), []), groups(defaultdict(list)))
w = defaultdict(lambda: w.clear() or len(w))
print(probe(w, ints)[-4:], len(w))
