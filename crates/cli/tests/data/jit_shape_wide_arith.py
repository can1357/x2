# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: jit_shape_wide_arith.py.out

def compute(n):
    total = 0.0
    x = 1 << 140
    for i in range(n):
        x += 3
        total += (x ** 2) / x / (1 << 140)
        total += 2 ** (-1 - (i & 1))
    return total, x - (1 << 140)

print(compute(650))
