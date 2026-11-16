# tier: 6
# features: enum
# expect: stdout
from enum import IntEnum
class E(IntEnum):
    A = 1
    B = 2
print(E.A == 1, E.A < E.B, E.A + E.B, str(E.A))
print(type(E.A + 1).__name__)
