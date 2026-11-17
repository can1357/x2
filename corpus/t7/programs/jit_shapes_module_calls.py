# tier: 7
# features: jit, loops, math, os
# expect: stdout
# Loops calling module functions through attributes (math.sqrt, os.fsencode, ...).
import math
import os
import operator

keys = [f"key-{i}-\u00e9" for i in range(600)]
encoded_total = 0
for k in keys:
    encoded_total += len(os.fsencode(k))
print(encoded_total)
print(sum(len(os.fsdecode(os.fsencode(k))) for k in keys))

roots = 0.0
floors = 0
for x in range(1, 3000):
    roots += math.sqrt(x)
    floors += math.floor(math.log2(x))
print(round(roots, 6), floors)

gcds = 0
for a in range(1, 800):
    gcds += math.gcd(a, 360) + math.isqrt(a)
print(gcds)

acc = 0
for i in range(2000):
    acc = operator.add(acc, operator.mul(i, i % 13))
print(acc)

hyp = 0.0
for i in range(1, 1000):
    hyp += math.hypot(i, i + 1) - math.copysign(1.0, -i)
print(round(hyp, 6))
joined = 0
for i in range(500):
    joined += len(os.path.join("base", str(i), "leaf.txt"))
print(joined, math.isclose(roots, 109493.13, rel_tol=1e-6))
