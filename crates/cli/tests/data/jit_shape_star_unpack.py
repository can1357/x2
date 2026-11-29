# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: jit_shape_star_unpack.py.out

# Starred unpacking of lists and tuples traces without a generic interpreter step.
def main():
    seq = [1, 2, 3, 4]
    s = 0
    for i in range(2000):
        t = (i, 6, 7)
        a, *b = seq
        c, *d, e = t
        *f, g = seq
        s += a + len(b) + c + len(d) + e + len(f) + g
        if i == 1000:
            seq.append(5)
    print(s)
main()
