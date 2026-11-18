# tier: 7
# features: program, jit, loops, range
# expect: stdout
# Nests of short `for` loops inside hot loops, which a trace of the outer loop unrolls with
# the range iterators kept out of memory (ADR 0161): trip counts that change after the trace
# exists, loops left early and iterators that outlive their loop, exceptions out of an
# unrolled loop, empty and negative ranges, items at the edge of the immediate ints, and a
# short loop that later runs long.
import sys


class Body:
    def __init__(self, k):
        self.x = float(k)
        self.v = 0.5 * k
        self.m = 1.0 + k


BODIES = [Body(k) for k in range(5)]
N = len(BODIES)


def advance(dt, bodies=BODIES):
    for i in range(N):
        a = bodies[i]
        for j in range(i + 1, N):
            b = bodies[j]
            d = a.x - b.x
            a.v -= d * b.m * dt
            b.v += d * a.m * dt
        a.x += dt * a.v


def nest_in_callee(steps):
    for _ in range(steps):
        advance(0.001)
    return sum(b.x * b.m + b.v for b in BODIES)


def trip_changes(rounds):
    global N
    total = 0.0
    for r in range(rounds):
        if r == rounds // 2:
            BODIES.append(Body(7))
            N = len(BODIES)
        elif r == rounds - 50:
            del BODIES[1:3]
            N = len(BODIES)
        advance(0.0005)
        total += BODIES[-1].x
    return total, N


def left_early(rounds):
    found = skipped = 0
    kept = []
    for r in range(rounds):
        it = None
        for j in range(r % 7, 9):
            if j * j > r % 23:
                found += j
                break
        else:
            skipped += 1
        it = iter(range(r % 5, 6))
        for j in it:
            if j == 4:
                break
        rest = list(it)
        if r % 997 == 0:
            kept.append((r, rest))
        found += len(rest)
    return found, skipped, kept


def raises_inside(rounds):
    caught = 0
    acc = 0
    for r in range(rounds):
        try:
            for j in range(-2, 3):
                acc += 12 // (j + 3 - (j + 3) * (j == 1 and r % 50 == 49))
        except ZeroDivisionError:
            caught += 1
    return caught, acc


def odd_ranges(rounds):
    acc = 0
    top = 2**46 - 1
    for r in range(rounds):
        for j in range(5, 5):
            acc += 1000
        for j in range(3, -4):
            acc += 1000
        for j in range(-3, 2):
            acc += j
        for j in range(top - 3, top):
            acc += j & 7
        for j in range(r % 3):
            acc += 1
        for j in range(0, 10, 3):
            acc += j
        for j in range(4, 0, -1):
            acc -= j
    last = None
    for j in range(top - 2, top + 3):
        last = j
    return acc, last, type(last).__name__


def pairs_and_rows(rounds):
    rows = [[float(i), float(i * i), 1.0] for i in range(4)]
    pairs = [(rows[i], rows[j]) for i in range(4) for j in range(i + 1, 4)]
    for _ in range(rounds):
        for (x1, y1, w1), b in pairs:
            b[2] += (x1 - b[0]) * 1e-6
        for row in rows:
            row[0] += row[2] * 1e-3
    return [round(v, 9) for row in rows for v in row]


def grows_long(n):
    acc = 0
    for i in range(n):
        acc += i * i
    return acc


def short_then_long():
    out = 0
    for r in range(4000):
        out += grows_long(3 + r % 4)
    for r in range(40):
        out += grows_long(900 + r)
    return out


def enclosed_by_while(rounds):
    r = acc = 0
    while r < rounds:
        for j in range(4):
            acc += j * r
        for item in (r, r + 1, r + 2):
            acc ^= item
        r += 1
    return acc


print('nest', round(nest_in_callee(4000), 6))
print('trip', trip_changes(3000))
print('early', left_early(5000))
print('raise', raises_inside(5000))
print('odd', odd_ranges(3000))
print('rows', pairs_and_rows(3000))
print('long', short_then_long())
print('while', enclosed_by_while(5000))
