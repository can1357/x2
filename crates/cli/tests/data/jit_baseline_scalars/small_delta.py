# RUN: --jit=off --baseline=always --jit-dump=trace -S %s
# STDOUT: small_delta.py.out

def up(x):
    x += 1
    return x
def down(x): return x - 1
def zero(x): return x + 0, x - 0
class N(int):
    def __iadd__(self, other): return 'iadd'
    def __sub__(self, other): return 'sub'
for _ in range(64):
    assert up(4) == 5 and down(9) == 8
print(up(2**46 - 1), down(-2**46), zero(-0.0), up(0.5), down(0.5), up(N(3)), down(N(3)))
