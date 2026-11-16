# tier: 6
# features: dataclasses
# expect: stdout
from dataclasses import dataclass, fields
@dataclass
class P:
    x: int
    y: int = 7
p = P(2)
print(p, p == P(2), p == (2, 7))
print([(f.name, f.init) for f in fields(P)])
