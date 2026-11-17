# tier: 4
# features: generators, yield_from, jit
# expect: stdout
# Recursion through `yield from` near and past the recursion limit in a hot loop: the chain
# that fits completes, the one that does not raises RecursionError.
import sys


def chain(level):
    if level == 0:
        yield 0
        return
    for _ in range(1):
        yield from chain(level - 1)


old = sys.getrecursionlimit()
sys.setrecursionlimit(200)
try:
    for _ in range(50):
        try:
            depth_ok = sum(chain(150))
        except RecursionError:
            depth_ok = "recursion"
    print("chain 150", depth_ok)
    for _ in range(50):
        try:
            deep = sum(chain(400))
        except RecursionError:
            deep = "recursion"
    print("chain 400", deep)
finally:
    sys.setrecursionlimit(old)
