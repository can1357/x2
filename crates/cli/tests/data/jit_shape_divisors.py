# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: 12037000
# STDOUT: 943381120589522
# STDOUT: 4066830912183763560
# STDOUT: 5350541242 5225264903
# STDOUT: 2050890
# STDOUT: -788129934789892731
# STDOUT: -4000 -4000
# STDOUT: 5999000 11993000

def masks(n, m, q):
    # `m` and `q` are locals holding powers of two: speculated, masked and shifted.
    total = 0
    x = -n
    for i in range(2 * n):
        total += (x % m) * 3 + (x // q)
        x += 7
    return total


def wide(n, m):
    seed = 1
    acc = 0
    for i in range(n):
        seed = (seed * 6364136223846793005 + 1442695040888963407) % m
        acc ^= seed - (1 << 62)
        acc += (acc // 4096) % 64
    return acc


def lcg31(n, a, c, m, mod):
    seed = 0
    total = 0
    for i in range(n):
        seed = (a * seed + c) % m
        total += seed % mod
        total -= (seed - m) // mod
    return total


def varying(n):
    # The divisor changes at every pass: the speculation is given up.
    total = 0
    d = 2
    for i in range(n):
        total += (i * 37 - 5000) % d + (i - 3000) // d
        d = d * 2 if d < 4096 else 2
    return total


def switched(n, ds):
    # A divisor that holds for a while, then another, then zero.
    total = 0
    try:
        for d in ds:
            for i in range(n):
                total += (i - 700) % d - (i - 700) // d
    except ZeroDivisionError:
        total = -total
    return total


class Ring:
    def __init__(self, size):
        self.size = size
        self.items = [0] * size

    def bump(self, n):
        for i in range(-n, n):
            self.items[i % self.size] += i // self.size
        return sum(self.items)


print(masks(2000, 8, 4))
print(masks(2000, 1 << 40, 1 << 20))
print(wide(5000, 1 << 62))
print(lcg31(5000, 1103515245, 12345, 1 << 31, 1000), lcg31(5000, 1103515245, 12345, 1 << 31, 1024))
print(varying(6000))
print(switched(1500, [16, 16, 64, 3, -4, True, 1 << 50, 0, 8]))
print(Ring(16).bump(4000), Ring(12).bump(4000))
print(masks(1000, 2, 2), masks(1000, 1, 1))
