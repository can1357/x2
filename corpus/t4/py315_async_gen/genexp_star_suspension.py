# tier: 4
# features: py315, generators, unpacking
# expect: stdout
# A starred generator expression suspends in the middle of an inner iterable.
log = []
def inner(tag, n):
    try:
        for i in range(n):
            yield f"{tag}{i}"
    finally:
        log.append(f"inner {tag} finalized")
def outer():
    try:
        for tag, n in [("a", 2), ("b", 3)]:
            yield inner(tag, n)
    finally:
        log.append("outer finalized")
g = (*it for it in outer())
print(next(g), next(g), next(g), log)
print(next(g), next(g), log)
try:
    next(g)
except StopIteration:
    print("exhausted", log)
log.clear()
g = (*it for it in outer())
print(list(g), log)
def gen_of_gens():
    yield (x * 10 for x in range(2))
    yield iter("xy")
print([*g for g in gen_of_gens()])
print(sum(*range(n) for n in range(4)))
