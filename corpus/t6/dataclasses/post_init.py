# tier: 6
# features: dataclasses
# expect: stdout
from dataclasses import dataclass, field, InitVar
@dataclass
class P:
    x: int
    scale: InitVar[int] = 2
    result: int = field(init=False)
    def __post_init__(self, scale): self.result = self.x * scale
print(P(3), P(3, 4))
try: P(3, result=1)
except Exception as e: print(type(e).__name__)
