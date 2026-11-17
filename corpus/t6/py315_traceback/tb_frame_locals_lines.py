# tier: 6
# features: traceback, frame, locals, generators
# expect: stdout
# Positions of traceback frames: cleanup reraises, running callers, finished generators.
import sys
class Manager:
    def __enter__(self):
        return self
    def __exit__(self, *exc):
        return False
def inner(x):
    y = x + 1
    raise KeyError(y)

def middle(a):
    b = a * 2
    with Manager():
        c = b + 1
        inner(c)

def outer():
    try:
        middle(4)
    finally:
        done = True
def show(tb):
    while tb is not None:
        f = tb.tb_frame
        first = f.f_code.co_firstlineno
        print(f.f_code.co_name, tb.tb_lineno - first, f.f_lineno - first, sorted(f.f_locals))
        tb = tb.tb_next

try:
    outer()
except KeyError as e:
    show(e.__traceback__.tb_next)

def probe():
    return sys._getframe(1)
def report(f):
    return f.f_lineno - f.f_code.co_firstlineno

def runner():
    f = probe()
    n = 1
    return report(f), n

print(runner())

def gen():
    yield 1
    q = 5
    return q

it = gen()
gf = it.gi_frame
next(it)
for _ in it:
    pass
print(gf.f_lineno - gen.__code__.co_firstlineno, dict(gf.f_locals))
