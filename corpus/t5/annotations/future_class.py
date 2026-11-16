# tier: 5
# features: annotations, pep649, pep749
# expect: stdout
from __future__ import annotations
class C:
 x: Missing
 def f(self, x: C) -> list[int]: pass
print(C.__annotations__)
print(C.f.__annotations__)
