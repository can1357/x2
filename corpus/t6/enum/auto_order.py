# tier: 6
# features: enum
# expect: stdout
from enum import Enum, auto
class E(Enum):
    A = auto()
    B = auto()
    C = auto()
print([(e.name, e.value) for e in E])
print(list(reversed(E)))
