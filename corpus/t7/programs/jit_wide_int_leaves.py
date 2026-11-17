# tier: 7
# features: program, jit, int, builtins
# expect: stdout
# Hot loops whose ints cross the immediate range (2**46), 2**62, 2**63 and 2**64 through
# builtin leaves (min, max, abs, divmod, pow, round, sum) with immediate, wide (64-bit) and
# big operands mixed: every boundary is crossed inside a compiled loop.


def doubling_max(n):
    a = 1
    for _ in range(n):
        a = a + max(a, a)
    return a


def doubling_min(n):
    a = -1
    for _ in range(n):
        a = a + min(a, a)
    return a


def max_times_two(n):
    a = 1
    for _ in range(n):
        a = max(a, 0) * 2
    return a


def mixed_leaves(start, steps, k):
    a = start
    acc = 0
    for i in range(steps):
        b = a * k + i
        acc += max(a, b) - min(a, b)
        acc += abs(a - b)
        q, r = divmod(b, 7)
        acc += q - r
        acc += round(b) - pow(i, 2)
        acc += sum((a, b, i))
        a = b
    return a, acc


def negations(n):
    a = 3
    total = 0
    for i in range(n):
        a = -(a * 3) if i % 2 else a * 3
        total += abs(a) % 1000003
        total += max(-a, a) % 97
    return a, total


def shifted(n):
    out = []
    for bits in range(40, n):
        x = 1 << bits
        y = x - 1
        out.append((max(x, y) - min(x, y), abs(-x) == x, divmod(x, 3)[1], round(y) == y))
    return out


def main():
    for n in (44, 45, 46, 47, 48, 61, 62, 63, 64, 65, 70):
        print("doubling", n, doubling_max(n) == 2**n, doubling_min(n) == -(2**n))
    print("times_two", [max_times_two(n) == 2**n for n in (45, 46, 47, 63, 64, 65)])
    for start in (1, 2**45 - 3, 2**46 + 5, 2**62 - 1, 2**63 - 9, 2**64 + 1, -(2**63)):
        for k in (1, 2, 3):
            print("mixed", start, k, mixed_leaves(start, 40, k))
    print("negations", negations(60))
    print("shifted", shifted(70))


main()
