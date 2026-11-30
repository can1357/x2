# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: 666666.6666666666 666666.6666666666 2000000.0 666666.6666666666 1333000.0

# Loops whose items are ints in their first runs and floats from then on (`fed`, a generator
# consumed by `sum`, as spectral-norm's; `plain`; `weighted`, whose item is unpacked from
# `enumerate`; `counted`, whose int sum is first retrained as a carried slot during the int
# runs): each is retrained once, then runs its float root. `flipping` gets int and
# float lists in turn: retrained at most once, then side traces; no anchor is given up.


def fed(a):
    return sum(x / 3 for x in a)


def plain(a):
    s = 0.0
    for x in a:
        s += x / 3
    return s


def weighted(a):
    return sum(x / (j + 1) * (j + 1) for j, x in enumerate(a))


def counted(a):
    s = 0
    for x in a:
        s += x / 3
    return s


def flipping(a):
    s = 0.0
    for x in a:
        s += x / 3
    return s


ints = list(range(2000))
floats = [i + 0.5 for i in range(2000)]
for _ in range(30):
    fed(ints), plain(ints), weighted(ints), counted(ints)
for _ in range(300):
    r = fed(floats), plain(floats), weighted(floats), counted(floats)
f = 0.0
for k in range(600):
    f += flipping(ints if k % 2 else floats)
print(*r, f / 300)
