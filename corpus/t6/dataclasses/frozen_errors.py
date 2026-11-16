# tier: 6
# features: dataclasses
# expect: stdout
from dataclasses import dataclass
@dataclass(frozen=True)
class P:
    x: int
p = P(1)
for action in ['set', 'delete']:
    try:
        if action == 'set': p.x = 2
        else: del p.x
    except Exception as e: print(type(e).__name__)
print(p)
