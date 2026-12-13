# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: 687942 212 600223 175988 417064 511525

# The sixth input and the site pointer are stack arguments on SysV x86-64.
# Keep all six values live across the allocating call to exercise spills too.
def mix(a, b, c, d, e, f):
    for i in range(400):
        a = ((a ^ b) + (c & d)) ^ (e | f)
    return a, b, c, d, e, f


print(*(v % 1000003 for v in mix(*(n ** 200 for n in range(17, 23)))))
