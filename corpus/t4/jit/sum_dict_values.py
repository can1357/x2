# tier: 4
# features: jit, dict
# expect: stdout
# `sum(d.values())` in a hot loop over a dict whose values change kind and size: ints,
# a float, a big int past the immediate range, a dict subclass and an emptied dict.


class D(dict):
    def values(self):
        return [1]


def run(n):
    d = {i: i * 3 for i in range(20)}
    total = 0
    for i in range(n):
        d[i % 20] = i
        if i == n // 4:
            d[99] = 0.5
        if i == n // 3:
            del d[99]
        if i == n // 2:
            d[98] = 2**62
        if i == 3 * n // 4:
            del d[98]
            d.clear()
        s = sum(d.values())
        total += s if isinstance(s, int) else 1000
        total += sum(D(a=1).values())
    return total


print(run(4000))
