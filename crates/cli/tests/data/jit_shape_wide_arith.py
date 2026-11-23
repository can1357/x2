def compute(n):
    total = 0.0
    x = 1 << 140
    for i in range(n):
        x += 3
        total += (x ** 2) / x / (1 << 140)
        total += 2 ** (-1 - (i & 1))
    return total, x - (1 << 140)

print(compute(650))
