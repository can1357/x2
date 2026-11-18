# tier: 4
# features: generators, jit
# expect: stdout
# Generator bodies that call functions in hot loops (ADR 0117): exits inside the callees at
# several depths, a callee whose effect comes before its exit, values changing type mid-run,
# exceptions raised by a callee and caught by the body, gi_running seen from a callee.
def leaf(x):
    return x * 2 + 1
def middle(x, k):
    if k % 97 == 13:
        x = float(x)
    return leaf(x) - 1
class Box:
    def __init__(self):
        self.n = 0
    def bump(self, v):
        self.n += 1
        return v if self.n % 211 else str(v)
def gen(n, box):
    for i in range(n):
        v = middle(i, i)
        yield box.bump(v)
def outer(n, box):
    yield from gen(n, box)
    yield -1
def lookup(d, k):
    return d[k]
def guarded(n):
    d = {i: i for i in range(0, n, 2)}
    for i in range(n):
        try:
            yield lookup(d, i)
        except KeyError:
            yield -i
def state(g):
    return g.gi_running
def watch(n, me):
    for i in range(n):
        yield state(me[0])
def main():
    box = Box()
    total = 0
    strs = 0
    for w in outer(3000, box):
        if type(w) is str:
            strs += 1
        else:
            total += w
    print(total, strs, box.n)
    print(sum(guarded(3000)))
    me = []
    g = watch(500, me)
    me.append(g)
    print(sum(1 for x in g if x))
main()
