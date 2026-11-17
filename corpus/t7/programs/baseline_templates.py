# tier: 7
# features: program, int, float, list, class, generator, exceptions
# expect: stdout
# The edges of the baseline tier's inline templates (docs/design/baseline-tier.md §5, §7),
# hot enough to compile under `--baseline=on`: int arithmetic across the immediate range
# (2**46), mixed int/float arithmetic and comparisons with NaN and signed zero, true division
# by zero, list and tuple indexing with negative and out-of-range indexes, list iteration
# that the loop body extends, range iteration near the end of the int range, attribute
# caches whose receivers change class, gain an instance attribute shadowing a method or
# have a class attribute replaced, direct calls that reach the recursion limit, and
# generators thrown into.
import math
import sys


def arith(n):
    big = 2**46 - 3
    out = []
    for i in range(n):
        out.append(big + i)
        out.append(-big - i)
        out.append((big - i) * 3)
        out.append(i * 1.5 - 2)
        out.append(i / 3)
        out.append((i & 6) | (i ^ 5))
    return out


def compares(values):
    picks = []
    for x in values:
        for y in values:
            row = 0
            if x < y:
                row |= 1
            if x <= y:
                row |= 2
            if x == y:
                row |= 4
            if x != y:
                row |= 8
            if x > y:
                row |= 16
            if x >= y:
                row |= 32
            picks.append(row)
    return picks


def divide(pairs):
    results = []
    for a, b in pairs:
        try:
            results.append(a / b)
        except ZeroDivisionError as error:
            results.append(str(error))
    return results


def index(seq, keys):
    out = []
    for k in keys:
        try:
            out.append(seq[k])
        except IndexError as error:
            out.append(type(error).__name__)
        except TypeError as error:
            out.append(str(error))
    return out


def store(items, keys):
    for k in keys:
        try:
            items[k] = k
        except IndexError:
            items.append(-1)
    return items


def grow(items):
    seen = 0
    for x in items:
        seen += x
        if len(items) < 12:
            items.append(x + 1)
    return seen, len(items)


def ranges():
    top = 2**46
    total = 0
    for i in range(top - 5, top + 3):
        total += i - top
    for i in range(10, -10, -3):
        total += i
    return total


class A:
    kind = "A"

    def __init__(self, x):
        self.x = x

    def get(self):
        return self.x


class B(A):
    kind = "B"

    def get(self):
        return -self.x


def poly(objects, rounds):
    total = []
    for _ in range(rounds):
        for o in objects:
            total.append((o.x, o.get(), o.kind))
    return total


def recurse(n):
    if n == 0:
        return 0
    return 1 + recurse(n - 1)


def gen(n):
    for i in range(n):
        try:
            yield i
        except ValueError as error:
            yield f"caught {error}"


def main():
    for _ in range(3):
        values = arith(40)
    print(values[:6], values[-6:], sum(v for v in values if isinstance(v, int)) % 1000003)
    nan = float("nan")
    print(compares([1, 2.5, -0.0, 0, nan, 2**46 - 1, True]))
    print(divide([(1, 2), (7, 0), (2.5, 0.0), (0, -0.0), (2**46 - 1, 7)]))
    print(index([10, 20, 30], [0, -1, -3, 3, -4, 2**46 - 1, True]))
    print(index((1, 2), [1, -2, 2, -3]))
    print(store([0, 0, 0], [0, -1, 5, -9]))
    print(grow([1, 2, 3]))
    print(ranges())
    objects = [A(1), B(2), A(3)]
    print(poly(objects, 2)[:6])
    objects[0].get = lambda: "shadowed"
    print(poly(objects, 1)[:3])
    A.kind = "A2"
    print(poly(objects, 1)[-3:])
    print(recurse(50))
    old = sys.getrecursionlimit()
    sys.setrecursionlimit(80)
    try:
        recurse(200)
    except RecursionError as error:
        print("RecursionError", error)
    sys.setrecursionlimit(old)
    g = gen(5)
    print(next(g), next(g), g.throw(ValueError("x")), next(g), list(g))
    print(math.isnan(nan * 2), -0.0 * 1, 0.0 * -1)


for _ in range(150):
    pass
main()
