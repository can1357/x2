# tier: 7
# features: kernel, math, comprehensions, float
# expect: stdout
import math


def entry(i, j):
    return 1.0 / ((i + j) * (i + j + 1) // 2 + i + 1)


def multiply(v, transpose):
    n = len(v)
    if transpose:
        return [sum(entry(j, i) * v[j] for j in range(n)) for i in range(n)]
    return [sum(entry(i, j) * v[j] for j in range(n)) for i in range(n)]


def product(v):
    return multiply(multiply(v, False), True)


def main():
    u = [1.0] * 8
    for _ in range(3):
        v = product(u)
        u = product(v)
    print('%.9f' % math.sqrt(sum(a * b for a, b in zip(u, v)) / sum(b * b for b in v)))


main()
