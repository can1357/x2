# tier: 6
# features: dataclasses
# expect: stdout
from dataclasses import dataclass
@dataclass(slots=True, kw_only=True)
class P:
    x: int
p = P(x=3)
print(p, hasattr(p, '__dict__'), P.__match_args__)
try: P(3)
except Exception as e: print(type(e).__name__)
try: p.y = 4
except Exception as e: print(type(e).__name__)
