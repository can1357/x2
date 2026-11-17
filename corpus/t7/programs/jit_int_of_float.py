# tier: 7
# features: program, jit, numbers
# expect: stdout
# `int(x)` of floats and ints in hot loops: under `--jit=on` a float truncates toward zero in
# the trace and converts under a guard; NaN, infinities and values beyond the immediate int
# range leave the trace, so the interpreter raises or builds the big int exactly.


def truncations(n):
    total = 0
    for i in range(n):
        x = (i - n / 2) * 0.37
        total += int(x) + int(-x) * 2 + int(i)
    return total


def pixels(n):
    grid = [0] * 64
    for i in range(n):
        y = (i * 0.618) % 1.0
        x = (i * 0.414) % 1.0
        grid[int(y * 7.999) * 8 + int(x * 7.999)] += 1
    return grid[:8], sum(grid)


def edges(n):
    out = []
    for i in range(n):
        v = float(i) - 0.5
        if i == n - 3:
            v = 1e300
        elif i == n - 2:
            v = -2.0 ** 70
        out.append(int(v))
    return out[:3], out[-3:]


def raising(n, bad):
    caught = []
    for value in (bad,):
        total = 0
        for i in range(n):
            x = i * 0.5
            if i == n - 1:
                x = value
            try:
                total += int(x)
            except (ValueError, OverflowError) as error:
                caught.append((type(error).__name__, str(error)))
    return total, caught


for n in (5, 300, 3000):
    print("truncations", n, truncations(n))
    print("pixels", n, pixels(n))
    print("edges", n, edges(n))
    print("nan", n, raising(n, float("nan")))
    print("inf", n, raising(n, float("-inf")))
