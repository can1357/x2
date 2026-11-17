# tier: 1
# features: int, arithmetic, loops, int-boundary
# expect: stdout
# Hot loops whose accumulators cross 2**46, 2**63 and 2**64 (traces must keep exact ints).
total = 0
for i in range(200_000):
    total += i * i
print(total, total > 2**46)
M = 0xFFFFFFFFFFFFFFFF
h = 0xcbf29ce484222325
for i in range(20_000):
    h = ((h ^ (i & 255)) * 0x100000001b3) & M
print(h, hex(h))
x = 88172645463325252
acc = 0
for i in range(20_000):
    x ^= (x << 13) & M
    x ^= x >> 7
    x ^= (x << 17) & M
    acc = (acc + x) % (2**61 - 1)
print(x, acc)
t = 1_700_000_000_000_000_000
deltas = 0
for i in range(20_000):
    u = t + i * 1_000_003
    deltas += (u - t) // 1000
    if u < t or u - t > 2**40:
        deltas -= 1
print(deltas)
down = 2**64 + 3
steps = 0
while down > 2**40:
    down = down - (down >> 3) - 1
    steps += 1
print(down, steps)
neg = -(2**46)
for i in range(5000):
    neg -= 2**50 + i
print(neg, neg < -(2**63), -neg % 1_000_007)
mix = 0
for i in range(5000):
    mix = (mix * 31 + i) & (2**63 - 1)
    mix ^= 2**62 if i % 3 else 1
print(mix)
