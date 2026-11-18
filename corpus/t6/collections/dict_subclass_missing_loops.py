# tier: 6
# features: collections, dict, dunders
# expect: stdout
from collections import Counter, OrderedDict, defaultdict
class Key:
    def __init__(self, n): self.n = n
    def __hash__(self): return self.n % 7
    def __eq__(self, other): return isinstance(other, Key) and other.n == self.n
class Sub(dict): pass
class Logged(dict):
    def __missing__(self, key):
        self[key] = len(self)
        return -1
def count(d, keys):
    for k in keys:
        d[k] += 1
    return d
def load(d, keys):
    out = []
    for k in keys:
        try:
            out.append(d[k])
        except KeyError as e:
            out.append(('KeyError', e.args))
    return out
keys = [(i * 7919) % 97 for i in range(3000)] + [2**46, -2**46 - 1, 'a', 'a' * 20, 1.5, True]
dd = count(defaultdict(int), keys)
print(len(dd), sum(dd.values()), dd[0], dd['a'], dd[True], type(dd).__name__)
print(sorted(count(Counter(), keys).most_common(3)))
print(sum(count(Sub(dict.fromkeys(keys, 0)), keys).values()), sum(count(OrderedDict.fromkeys(keys, 0), keys).values()))
lg = Logged()
print(load(lg, keys[:2000])[-5:], len(lg), lg[keys[3]])
phases = [int, list, lambda: 'f', None, str]
def phased(d, out):
    for i in range(2500):
        if i % 500 == 0:
            d.default_factory = phases[i // 500]
        try:
            out.append(d[i // 2])
        except KeyError as e:
            out.append(e.args[0])
    return len(d), out[::251], out[1500:1504]
print(*phased(defaultdict(int), []))
def factory():
    sd['k'] = 'inner'
    return 'outer'
sd = defaultdict(factory)
print(sd['k'], sd['k'])
mixed = count(defaultdict(int), [Key(i % 30) if i % 3 else i % 30 for i in range(1500)])
print(len(mixed), sum(mixed.values()))
late = Sub()
res = load(late, range(1200))
Sub.__missing__ = lambda self, k: k * 2
res += load(late, range(1200))
Sub.__getitem__ = lambda self, k: 'over'
res += load(late, range(1200))
print(res[0], res[1199], res[1200], res[2399], res[2400], len(late))
