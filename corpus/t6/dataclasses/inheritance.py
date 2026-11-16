# tier: 6
# features: dataclasses
# expect: stdout
from dataclasses import dataclass, fields
@dataclass
class Base:
    x: int = 1
    y: int = 2
@dataclass
class Child(Base):
    x: int = 9
    z: int = 3
print(Child(), Child(4, 5, 6))
print([f.name for f in fields(Child)])
