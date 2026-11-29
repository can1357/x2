# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: 86368517632 ['a', 'c', 'm', 'seed'] 31996000

def lcg(seed):
    a = 1103515245
    c = 12345
    m = 1 << 31
    while True:
        # `a * seed + c` leaves the immediate range: a 64-bit temporary, dead at the yield.
        seed = (a * seed + c) % m
        yield seed


def echo():
    got = 0
    total = 0
    while True:
        got = yield total + (got << 70 >> 70)
        total += got


def main():
    rng = lcg(1)
    acc = 0
    for i in range(8000):
        acc ^= next(rng)
    gen = echo()
    next(gen)
    for i in range(8000):
        acc += gen.send(i)
    print(acc, sorted(rng.gi_frame.f_locals), gen.gi_frame.f_locals["total"])


main()
