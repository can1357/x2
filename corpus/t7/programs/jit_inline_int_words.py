# tier: 7
# features: program, jit, int
# expect: stdout
# A full product can survive a side exit even when only its low word is hot.

M = (1 << 64) - 1
C = 0x9E3779B97F4A7C15


def mix(n, x):
    escaped = []
    total = 0
    for i in range(n):
        x = (x + C) & M
        product = (x ^ (x >> 31)) * M
        alias = product
        word = product & M
        total += word >> 18
        if i % 1001 == 1000:
            escaped.append((product, product is alias, hash(product) == hash(int(str(product))), word))
    return total, escaped


def bounds(x, y):
    product = x * y
    delta = x - y
    return (product, product & M, (x + y) & M, delta, x < y, x == y,
            x >= y, (product & M) >> 63)


class Custom(int):
    def __mul__(self, other):
        return -123

    def __lt__(self, other):
        return True


def main():
    print(mix(5005, M))
    # Reading key as an arithmetic operand must not replace it with a copy, either
    # inside the trace or at a side exit. Use a heap object (not a constant identity).
    shared = int("1125899906842625")
    failures = 0
    first = None
    for i in range(5000):
        key = shared
        first = key + 1
        if key is not shared:
            failures += 1
    print(failures, first)
    key = 0xF123456789ABCDEF
    cases = ((M, M), (1 << 63, M), (-(1 << 63), M), (1 << 46, 1),
             (M, -1), ((1 << 127) - 1, 1), (-(1 << 127), 1),
             (-(1 << 140), M), (1 << 64, 1 << 63), (key, key),
             (True, key), (Custom(key), M))
    for _ in range(1000):
        bounds(key, M)
    for x, y in cases:
        print(bounds(x, y))


main()
