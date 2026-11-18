# tier: 4
# features: functions, classes, jit
# expect: stdout
# `==`/`!=` of objects equal only when identical (functions, classes, modules, instances,
# `None`) in short-circuit conditions of a hot loop whose operands change between calls.
import math
import sys


def f0(x): return False
def f1(x): return False
def f2(x): return False
def f3(x): return x == 3
def f4(x): return x == 4


class A:
    pass


B = type("B", (A,), {})


preds = [f0, f1, f2, f3, f4]
a = A()


def check(predicate, obj, bad):
    for other in preds:
        if other is predicate:
            continue
        if (predicate == f0 or predicate == f1) and other == f3:
            continue
        if predicate == f2 and other == f4:
            pass
        elif other(obj):
            bad.append((predicate.__name__, other.__name__))


def mixed(items):
    hits = 0
    for x, y in items:
        if x == y or (x != None and y == A):
            hits += 1
    return hits


def main():
    bad, total = [], 0
    pairs = [(A, A), (A, B), (None, A), (math, sys), (sys, sys), (a, a), (a, A()), (None, None),
             (f0, f0), (f0, f1), (B, A)]
    for rnd in range(150):
        check(f0, 3, bad)
        check(f2, 4, bad)
        check(f1, 0, bad)
        total += mixed(pairs[rnd % 11:] + pairs[: rnd % 11])
    print(sorted(set(bad)), total)


main()
