# spectral-norm's inner loop as a counted while loop, warm: the trace of `counted` should
# compute `ij * (ij + 1) // 2 + i + 1` unchecked in its loop body.
def eval_A(i, j):
    ij = i + j
    return ij * (ij + 1) // 2 + i + 1


def counted(u, i, n):
    t = 0.0
    j = 0
    while j < n:
        t += u[j] / eval_A(i, j)
        j += 1
    return t


u = [1.0] * 2000
s = 0.0
for i in range(50):
    s += counted(u, i, 2000)
print(s)
