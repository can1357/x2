# tier: 1
# features: iteration, jit
# expect: stdout
# `for x in reversed(xs)` over lists in hot loops: empty and one-item lists, a list that
# shrinks or grows while it is walked backwards, `break` out of the loop, and the iterator's
# state (length hint) after the loop ends or stops early.


def walk(n):
    total = 0
    hints = []
    for i in range(n):
        xs = list(range(i % 6))
        for x in reversed(xs):
            total += x * 3 - i % 4
        it = reversed(xs)
        for x in it:
            if x == 2:
                break
        if i % 500 == 3:
            hints.append(it.__length_hint__())
        ys = [1, 2, 3, 4, 5]
        for y in reversed(ys):
            if y == 4 and i % 3 == 0:
                ys.pop()
                ys.pop()
            total += y
        zs = [7, 8]
        for z in reversed(zs):
            if len(zs) < 4:
                zs.append(z)
            total += z
    return total, hints


def exhausted(n):
    out = []
    for i in range(n):
        it = reversed([i, i + 1, i + 2])
        s = 0
        for v in it:
            s += v
        if i % 700 == 0:
            out.append((s, it.__length_hint__(), list(it)))
    return out


print(walk(3000))
print(exhausted(2000))
