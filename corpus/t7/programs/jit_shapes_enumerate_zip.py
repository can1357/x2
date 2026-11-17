# tier: 7
# features: jit, loops, iterators
# expect: stdout
# enumerate and zip, fused into one loop header and used separately.
xs = list(range(0, 3000, 3))
ys = [v * 7 % 101 for v in range(1000)]
zs = "abcdefghij" * 100

fused = 0
for i, (x, y) in enumerate(zip(xs, ys)):
    fused += i * x - y
print(fused)

unfused = 0
for i, x in enumerate(xs):
    unfused += i * x - ys[i]
print(unfused == fused, unfused)

zipped = 0
for x, y, z in zip(xs, ys, zs):
    zipped += x + y + ord(z)
print(zipped)

started = 0
for i, z in enumerate(zs, start=100):
    if z in "aeiou":
        started += i
print(started)

strict = 0
try:
    for a, b in zip(range(400), range(399), strict=True):
        strict += a * b
except ValueError as exc:
    print("ValueError", exc)
print(strict)
nested = 0
for i, row in enumerate(zip(*[range(j, j + 300) for j in range(5)])):
    nested += i * sum(row)
print(nested)
