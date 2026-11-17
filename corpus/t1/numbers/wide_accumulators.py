# tier: 1
# features: int, arithmetic, loops, int-boundary
# expect: stdout
# Hot accumulators that start beyond, cross, or straddle 2**46, 2**63 and -2**63.
def acc(start, n, step):
    s = start
    for i in range(n):
        s += i * step
    return s

def dec(start, n, step):
    s = start
    for i in range(n):
        s -= i * step
    return s

print(acc(0, 5000, 1), acc(2**46 - 6_000_000, 5000, 1), acc(2**50, 5000, 3))
print(acc(2**63 - 10_000_000, 5000, 1), acc(-(2**63), 5000, 1), acc(2**64, 5000, -1))
print(dec(-(2**46) + 6_000_000, 5000, 1), dec(-(2**63) + 10_000_000, 5000, 1))
print(acc(2**62, 5000, 2**50), dec(0, 5000, 2**44), acc(-(2**63) + 1, 3000, -1))
def mixed(n):
    s = 2**47
    t = True
    for i in range(n):
        s += t
        s -= i
        s += 0x1234_5678_9ABC
        if i % 1000 == 999:
            s += 0.5 if i == 2999 else 0
    return s
print(mixed(4000))
def masked(n):
    h = 2**46 + 12345
    m = 2**62 - 1
    out = []
    for i in range(n):
        h += i * 7919
        h = h & m
        h ^= 2**61
        if i % 997 == 0:
            out.append(h % 100_003)
    return h, out
print(masked(6000))
def index_after(n):
    data = list(range(100))
    s = 2**46 - 3
    total = 0
    for i in range(n):
        s += 1
        total += data[(s - 2**46 + 50) % 100]
        s -= 1
    return total, s
print(index_after(3000))
