# tier: 6
# features: enum
# expect: stdout
from enum import Flag, auto
class F(Flag):
    A = auto()
    B = auto()
    C = auto()
x = F.A | F.C
print(x.name, x.value, (~x).name)
print(F.A in x, F.B in x, bool(F(0)))
print([v.name for v in x])
