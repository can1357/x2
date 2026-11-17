# tier: 1
# features: comprehensions, generators, closures, jit
# expect: stdout
# A list comprehension and a generator expression over lists that the enclosing hot loop
# keeps growing or rebuilding: each inner loop gets a fresh list iterator per outer
# iteration, and its items must be the list's (jitfuzz findings on x2-w5).


def growing(n):
    lst = []
    out = 0
    for i in range(n):
        lst.append(i * 1 % 2)
        sq = [x * x for x in lst if x % 2]
        out += len(sq)
    return out, sq[:3]


def mk(k):
    return k


def closures(n):
    fs = [mk(j) for j in range(1)]
    late = [lambda: j for j in range(1)]
    t = 0
    for i in range(n):
        t += sum((g() for g in late))
        fs.append(mk(i)) if i % 1 == 0 else None
    return t, len(fs)


def rebuilt(n):
    total = 0
    for i in range(n):
        row = [i, i + 1.5, "s" * (i % 3), None]
        total += sum(1 for x in row if x)
        total += len([y for y in (i, -i, i * 2) if y > 0])
    return total


for n in (3, 6, 50, 400):
    print(n, growing(n), closures(n), rebuilt(n))
