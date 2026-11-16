# tier: 6
# features: dataclasses
# expect: stdout
from dataclasses import dataclass, field
@dataclass(order=True)
class P:
    x: int
    y: int = field(compare=False)
print(P(1, 9) == P(1, 0), P(1, 9) < P(2, 0))
print(sorted([P(2, 1), P(1, 7)]))
try: print(P(1, 2) < (1, 2))
except Exception as e: print(type(e).__name__)
