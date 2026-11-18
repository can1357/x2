# tier: 7
# features: program, jit, float, attributes
# expect: stdout
# Attributes a loop stores floats into several times per iteration: the trace leaves the
# stores to its exits. Memory must be what the interpreter would have left wherever the
# loop is left (between two stores of one iteration, at a guard that two objects are one,
# by an exception), while tuples are allocated with stores pending, when another function
# reads the attribute, and when the attribute changes type.
class P:
    def __init__(self, x, v):
        self.x = x
        self.v = v


def bump(p, q, n, cut):
    for i in range(n):
        p.x += 1.5
        if i == cut:
            return i, p.x, q.x, p.v, q.v
        p.x += q.v
        q.x -= 0.25
        p.v += p.x * 1e-3
        q.x += p.v
        p.v -= 0.125
    return n, p.x, q.x, p.v, q.v


def collect(p, n):
    out = []
    for i in range(n):
        p.x += 0.5
        out.append((i, i + 1))
        p.x += 0.25
        if i % 97 == 96:
            out = out[-3:]
        p.v += p.x
    return len(out), out[-1], p.x, p.v


def peek(p):
    return p.x + p.v


def watched(p, n):
    total = 0.0
    for i in range(n):
        p.x += 1.0
        total += peek(p)
        p.x += 0.5
    return total, p.x


def divide(p, q, n):
    for i in range(n):
        p.x += 1.0
        p.v = p.x / q.x
        q.x -= 1.0
        p.x += p.v
    return p.x


def retype(p, n):
    for i in range(n):
        p.x += 1.0
        if i == n - 5:
            p.x = int(p.x)
        p.x += 0.5 if isinstance(p.x, float) else 1
    return p.x, type(p.x).__name__


a, b = P(1.0, 0.5), P(2.0, -0.25)
print('bump', bump(a, b, 2000, -1))
print('bump cut', bump(a, b, 2000, 1500), (a.x, b.x, a.v, b.v))
print('bump cut early', bump(a, b, 2000, 3), (a.x, b.x, a.v, b.v))
print('bump same', bump(a, a, 300, -1), (a.x, a.v))
print('bump', bump(b, a, 1000, 999))
c = P(0.0, 0.0)
print('collect', collect(c, 3000), (c.x, c.v))
d = P(1.0, 2.0)
print('watched', watched(d, 2000), d.x)
e, f = P(0.0, 0.0), P(600.5, 0.0)
try:
    divide(e, f, 3000)
except ZeroDivisionError:
    print('divide by zero at', e.x, e.v, f.x)
f.x = 600.0
e.x = e.v = 0.0
try:
    divide(e, f, 3000)
except ZeroDivisionError:
    print('divide by zero at', e.x, e.v, f.x)
g = P(0.0, 0.0)
print('retype', retype(g, 500), g.x)
