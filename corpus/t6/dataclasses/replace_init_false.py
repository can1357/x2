# tier: 6
# features: dataclasses
# expect: stdout
from dataclasses import dataclass, field, replace
@dataclass
class P:
    x: int
    twice: int = field(init=False)
    def __post_init__(self): self.twice = self.x * 2
p = P(2)
p.twice = 99
print(replace(p, x=3), p)
try: replace(p, twice=1)
except Exception as e: print(type(e).__name__)
