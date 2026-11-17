# tier: 7
# features: program, jit, wide_ints
# expect: stdout
# A jitfuzz program whose checksum loop keeps a wide int (above 2**46) in a register when a side
# trace starts from its exit and reaches a generic step: the step must see it boxed.
_CK = 0
def _r(v, d=0):
    t = type(v)
    if v is None or t in (int, float, str, bool, bytes, complex):
        return repr(v)
    if d > 6:
        return '...'
    if t is list:
        return '[' + ','.join([_r(x, d + 1) for x in v]) + ']'
    if t is tuple:
        return '(' + ','.join([_r(x, d + 1) for x in v]) + ')'
    if t is dict:
        return '{' + ','.join([_r(k, d + 1) + ':' + _r(x, d + 1) for k, x in v.items()]) + '}'
    if t in (set, frozenset):
        return t.__name__ + '{' + ','.join(sorted([_r(x, d + 1) for x in v])) + '}'
    if isinstance(v, BaseException):
        return t.__name__ + _r(v.args, d + 1)
    if isinstance(v, (int, float, str)):
        return t.__name__ + ':' + repr(v)
    if isinstance(v, type) or callable(v):
        return '<' + getattr(v, '__name__', t.__name__) + '>'
    slots = [s for k in t.__mro__ for s in k.__dict__.get('__slots__', ())]
    if slots:
        return t.__name__ + _r([getattr(v, s, '?') for s in slots], d + 1)
    if hasattr(v, '__dict__'):
        return t.__name__ + _r(sorted(vars(v).items()), d + 1)
    return '<' + t.__name__ + '>'
def _cp(tag, v):
    global _CK
    s = _r(v)
    h = _CK
    for ch in s:
        h = (h * 1000003 + ord(ch)) & 0xFFFFFFFFFFFF
    _CK = h
    print(tag, s if len(s) <= 240 else s[:240] + '...')
LOG = []
_PAD = [str(j) * 27 for j in range(225)]
def nest1():
    t = 0
    s = 0
    brk = 0
    nb = 0
    for i in range(12):
        for j in range(13 - i % 5):
            t ^= (((s - 1) << 4)) & 0xFFFFFFFF
            for k in range(j % 4):
                s += k * j - i
        else:
            nb += 1
        s = (s + (i & max(i, s))) % (2**64 + 13)
        if i % 3 == 0:
            _cp('nest1.i', (t, s))
    w = 0
    while w < 12:
        w += 1
        v = w
        while v > 1:
            v = v // 2 if v % 2 == 0 else 3 * v + 1
            s += 1
    return t, s, brk, nb
_cp('nest1', nest1())
def tsw2(n):
    acc = 0
    cnt = 0
    x = 3
    vals = [0.5, 2**70 + 1, -7, True]
    for i in range(n):
        x = vals[i % 4]
        acc = (acc + x * 3) % 1000003
        if x > 2:
            acc += 1
        acc += abs(x) % 97
        y = -x
        acc += y // 2 % 13
        cnt += 1
        if i % 3 == 0:
            _cp('tsw2.i', acc)
    return acc, cnt
_cp('tsw2', tsw2(150))
class N3:
    def __init__(self, w, kids):
        self.w = w
        self.kids = kids
    def best(self, lim):
        x = None
        for x in self.kids:
            if x.w > lim:
                return x
        return x
    def total(self):
        t = self.w
        for k in self.kids:
            t += k.total()
        return t
class L3(N3):
    def best(self, lim):
        return self
    def total(self):
        return self.w * 5
class M3(N3):
    def best(self, lim):
        i = 0
        while i < len(self.kids):
            if self.kids[i].w >= lim:
                return self.kids[i]
            i += 1
        return None
def tree3(d, w):
    if d == 0:
        return L3(w, [])
    cls = (N3, M3)[w % 2]
    return cls(w, [tree3(d - 1, w * 3 + j) for j in range(3)])
def cl3(n):
    root = tree3(2, 1)
    t = 0
    for i in range(n):
        b = root.best(i % 39)
        if b is not None:
            t += b.w + b.total() % 97
        for k in root.kids:
            nb = k.best(i)
            t += 0 if nb is None else nb.w % 5
    return t
_cp('cl3', cl3(150))
def h4_side(x, i):
    return (x ^ i) & 1023
def h4_4(x, i):
    return (x << 1) & 0xFFFF
def h4_3(x, i):
    if i >= 136:
        x = str(x)[:3]
        return len(x)
    return h4_4(x + 1, i)
def h4_2(x, i):
    return h4_3(i=i, x=x - 1)
def h4_1(x, i):
    if i % 9 == 2:
        raise KeyError('k' + str(i))
    return h4_2(x + 1, i)
def inl4(n):
    t = 0
    errs = 0
    last = ''
    for i in range(n):
        v = h4_1(t % 1000, i)
        if isinstance(v, (int, float)):
            t = (t + v) % 1000003
        else:
            t += 1
    return t, errs, last
try:
    _cp('inl4', inl4(150))
except Exception as e:
    _cp('inl4e', type(e).__name__)
def cont5(n):
    lst = []
    d = {}
    st = set()
    tp = ()
    hits = 0
    m = [[0, 0], [0, 0], [0, 0]]
    for i in range(n):
        lst.append(i * 3 % 7)
        hits += (i, 1) < (i, 2) and [i] == [i]
        if i % 7 == 3 and (i % 5) in d:
            del d[i % 5]
        m[i % 3][i % 2] += i
        lst.insert(1, i)
        lst.reverse()
        if len(lst) > 6:
            del lst[i % len(lst)]
        lst.sort()
    return lst, d, sorted(st), tp, hits, m
_cp('cont5', cont5(5))
_cp('globals', {k: v for k, v in globals().items() if not k.startswith('_') and type(v) in (int, float, str, bool, list, tuple, dict)})
print('checksum', _CK)
