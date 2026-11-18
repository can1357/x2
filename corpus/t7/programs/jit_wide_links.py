# tier: 7
# features: program, jit, int, generators
# expect: stdout
# Wide (`i64`) accumulators around the immediate range: side traces whose tail links back to
# the loop write a wide value of their last snapshot as an int when it fits and leave through
# that snapshot when it does not; a generator body's wide local stays exact across exits.
def g(start, n, step):
    t = start
    out = []
    for i in range(n):
        if i % 3 == 0:
            t += i * step
        else:
            t -= i
        if i % 97 == 0:
            out.append(t)
    return t, out[-3:]

def gen_sum(start, n):
    def gen():
        t = start
        for i in range(n):
            t += i if i % 2 else -i
            yield t
    s = 0
    for v in gen():
        s ^= v & 0xffff
    return s

for start in (1 << 50, (1 << 46) - 3000, -(1 << 46) + 50, 5, -(1 << 62)):
    for step in (1, 1 << 20, -(1 << 30)):
        print(g(start, 3000, step))
    print(gen_sum(start, 3000))
