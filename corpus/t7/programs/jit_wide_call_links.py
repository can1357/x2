# tier: 7
# features: program, jit, int, recursion
# expect: stdout
# Wide (`i64`) values in the last snapshot of call, up-recursion and return links: arguments
# and results around the immediate range (2**46) and beyond 2**63 (big ints): the link stores
# a wide value that fits as an int and leaves through its snapshot when it does not.


def acc(n, t, step):
    if n == 0:
        return t
    return acc(n - 1, t + step, step) - 1


def down(n, t):
    if n <= 1:
        return t
    a = down(n - 1, t + 7)
    return a + (1 << 45)


def fibw(n, base):
    if n < 2:
        return base + n
    return fibw(n - 1, base) + fibw(n - 2, base)


def caller(k, base):
    total = 0
    for i in range(k):
        total ^= leaf(base + i * (1 << 40)) & 0xFFFFFFFF
    return total


def leaf(x):
    return x * 3 - (x >> 2)


starts = ((1 << 46) - 5000, -(1 << 46) + 300, 1 << 50, (1 << 62) - 10, -(1 << 63) + 3, 17)
for start in starts:
    for step in (1, 1 << 30, -(1 << 33), 1 << 44):
        print(acc(150, start, step))
    print(down(120, start))
    print(fibw(14, start))
    print(caller(400, start))
