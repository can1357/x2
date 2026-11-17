# tier: 1
# features: py315, comprehensions, unpacking, generators
# expect: stdout
# PEP 798: a starred element in a generator expression yields lazily.
log = []
def source(n):
    log.append(f"source {n}")
    for i in range(n):
        log.append(f"yield {n}.{i}")
        yield i
gen = (*source(n) for n in [2, 0, 1])
print(type(gen).__name__, log)
print(next(gen), log)
print(next(gen), log)
print(list(gen), log)
# As the sole argument of a call, no extra parentheses are needed.
print(sum(*r for r in [range(3), range(10, 12)]))
print(tuple(*s for s in ["ab", "c"]))
print(max(*p for p in [(3, 9), (4,)]))
print("-".join(*w for w in [["a", "b"], ["c"]]))
# An exhausted generator stays exhausted.
g2 = (*x for x in [[1]])
print(list(g2), list(g2))
