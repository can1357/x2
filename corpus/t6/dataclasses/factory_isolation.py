# tier: 6
# features: dataclasses
# expect: stdout
from dataclasses import dataclass, field
@dataclass
class Box:
    items: list = field(default_factory=list)
a, b = Box(), Box()
a.items.append(1)
print(a, b, a.items is b.items)
