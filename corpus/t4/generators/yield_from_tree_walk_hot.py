# tier: 4
# features: generators, yield_from, recursion
# expect: stdout
# Recursive `yield from` over nested lists (yielding nothing: the walk itself is the
# point), each level a fresh generator, consumed by
# `list(...)` in a hot loop. Under the JIT the nested generators are made inside inlined
# generator bodies and side traces start inside them: their heads write the generators'
# images and run their write barriers (x86-64 passed the barrier's arguments swapped, which
# `--gc-stress --jit on` turned into a crash once the generators were old).


def walk(t):
    if isinstance(t, (list, tuple)):
        for x in t:
            yield from walk(x)


TREE = [[1, 2], [1, [1, [1]]]]


def run(n):
    count = 0
    for i in range(n):
        count += len(list(walk([TREE, [i, [i + 1]]])))
    return count


print(run(17), run(300))
print(list(walk([[], [[]], ([[9]],)])), list(walk(5)))
