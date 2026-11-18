# tier: 4
# features: generators, recursion, jit
# expect: stdout
# Calls inside generator bodies that a trace links instead of inlining: a callee with a
# loop of its own, recursion, and a call above a delegating chain; exits inside the
# callee find the generator frames running (gi_running, gi_frame, tracebacks).
import sys
def summed(n):
    s = 0
    for k in range(n):
        s += k
    return s
def fact(n):
    return 1 if n <= 1 else n * fact(n - 1)
def peek(g):
    f = sys._getframe(1)
    return g.gi_running, f.f_code.co_name
def gen(n, holder):
    for i in range(n):
        yield summed(i % 7) + fact(i % 9)
        if i % 50 == 49:
            yield peek(holder[0])
def outer(n, holder):
    r = yield from gen(n, holder)
    return r
def run(n):
    holder = [None]
    holder[0] = g = outer(n, holder)
    out = [v for v in g]
    return sum(v for v in out if isinstance(v, int)), [v for v in out if not isinstance(v, int)][:2]
print(run(2000))
def g3(i, holder):
    yield summed(i % 7)
    yield fact(i % 9)
    if i % 100 == 99:
        yield peek(holder[0])
def run3(n):
    total, seen, holder = 0, [], [None]
    for i in range(n):
        holder[0] = g = g3(i, holder)
        for v in g:
            if isinstance(v, int):
                total += v
            else:
                seen.append(v)
    return total, seen[:2], len(seen)
print(run3(3000))
