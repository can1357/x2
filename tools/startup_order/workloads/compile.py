# First-compile workload for generate.py (ADR 0212), run before jit.py: one small integer loop,
# the shape of most programs' first hot loop, so the code its compile runs comes first in the
# compilation block. The loop body uses the common integer operators, so their recorders are
# among it.


def mix(n):
    total = 0
    for i in range(n):
        total += (i ^ 3) + (i & 7) - (i | 1) + i * 2 + (i << 1) + (i >> 1) + i // 3 + i % 5
        if total > 1 << 40:
            total = 0
    return total


print(mix(1000))
