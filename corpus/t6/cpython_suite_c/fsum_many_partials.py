# tier: 6
# features: math, cpython_suite
# expect: stdout
# math.fsum keeps more than 64 nonoverlapping partials when the summands span a wide
# exponent range (test_statistics' NormalDist.overlap cross-check).
import math

values = []
for k in range(0, 1074, 27):
    values.append(2.0 ** -k)
    values.append((2.0 ** 53 - 1) * 2.0 ** (-k - 80))
print(len(values))
print(math.fsum(values).hex())
print(math.fsum(reversed(values)).hex())
print(math.fsum(values + [-v for v in values]))
pdf = [math.exp(-x * x / 2) for x in [i / 4 for i in range(-160, 160)]]
print(math.fsum(pdf).hex())
