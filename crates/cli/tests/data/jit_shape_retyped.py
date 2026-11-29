# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: jit_shape_retyped.py.out

# A float accumulator that becomes an int and back, phase after phase (`flip`), or once
# (`once`): each loop is retrained once and no anchor is given up.


def flip(n):
    s = 0.0
    total = 0
    for i in range(n):
        s += i & 3
        if i & 8191 == 8191:
            total += int(s)
            s = int(s) if i & 8192 else float(s)
    return total, s


def once(n):
    s = 0.0
    for i in range(n):
        if i == n // 3:
            s = int(s)
        s += i & 3
    return s


print(flip(300000), once(300000))
