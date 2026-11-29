# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: jit_shape_parity.py.out

# A counted loop whose body branches on the counter's parity, about fifteen instructions an
# iteration: the strip unroll records a group of two (or four) iterations, never three, so the
# loop body stays in phase with the pre-roll and the parity guards never exit.
def main():
    t = 0
    u = 0
    for i in range(20000):
        u = u + 1
        u = u + 1
        u = u + 1
        u = u + 1
        u = u + 1
        u = u + 1
        u = u + 1
        u = u + 1
        u = u + 1
        u = u + 1
        u = u + 1
        u = u + 1
        u = u + 1
        u = u + 1
        if i & 1:
            t += 3
        else:
            t -= 1
    print(t, u)


main()
