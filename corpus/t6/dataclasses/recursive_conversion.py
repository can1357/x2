# tier: 6
# features: dataclasses
# expect: stdout
from dataclasses import dataclass, asdict, astuple
@dataclass
class P:
    x: int
@dataclass
class Box:
    values: list
b = Box([P(2)])
d = asdict(b)
t = astuple(b)
b.values[0].x = 8
print(d, t, b)
