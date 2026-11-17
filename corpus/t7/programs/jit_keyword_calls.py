# tier: 7
# features: program, jit, calls, keywords
# expect: stdout
# Calls the JIT recorder binds at recording, each in a loop hot enough to be traced:
# keywords by name, positional and keyword-only defaults, `*args`/`**kwargs` parameters,
# bound methods called with keywords, `f(*args, **kwargs)` with packs built in the loop,
# a decorator-style forwarder, and a keyword-only default changed in place mid-loop.

def kw_only(a, b=2, *, c=3):
    return a + b + c

def star_params(a, *args, k=1, **kw):
    return (a, args, k, len(kw), kw.get('z'), kw.get('y', 0))

class Holder:
    def __init__(self, scale):
        self.scale = scale

    def m(self, a, b=2, *, c=3):
        return self.scale * (a * b + c)

def forward(*args, **kwargs):
    return kw_only(*args, **kwargs)

def keywords(n):
    t = 0
    for i in range(n):
        t += kw_only(i, c=1) + kw_only(i) + kw_only(i, 5, c=i) + kw_only(b=i, a=1)
    return t

def stars(n):
    last = None
    count = 0
    for i in range(n):
        last = (star_params(i, 1, 2), star_params(i, k=2, z=3, y=4), star_params(i))
        count += len(last[0][1]) + last[1][3]
    return count, last

def methods(n):
    m = Holder(3).m
    t = 0
    for i in range(n):
        t += m(i, c=1) + m(a=i, b=3) + m(i)
    return t

def packs(n):
    args = (1, 2)
    kw = {'c': 4}
    t = 0
    for i in range(n):
        t += kw_only(*(i, 1)) + kw_only(*args) + kw_only(i, **kw) + kw_only(*[i], **kw)
        t += star_params(i, *args)[0] + forward(i, c=2) + forward(i, 3) + forward(*args, **kw)
    return t

def kwdefault_reads(n):
    t = 0
    for i in range(n):
        t += kw_only(i)
        if i == n // 2:
            kw_only.__kwdefaults__['c'] = 10
    kw_only.__kwdefaults__['c'] = 3
    return t

def defaults_swapped(n):
    t = 0
    for i in range(n):
        t += kw_only(i, c=0)
        if i == n // 2:
            kw_only.__defaults__ = (100,)
    kw_only.__defaults__ = (2,)
    return t

for n in (5, 3000):
    print(keywords(n), stars(n), methods(n), packs(n), kwdefault_reads(n), defaults_swapped(n))
