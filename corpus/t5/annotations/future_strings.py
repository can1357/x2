# tier: 5
# features: annotations, pep649, pep749
# expect: stdout
from __future__ import annotations
def mark():
 print('unexpected')
 return int
def f(x: mark()) -> Missing: pass
print(f.__annotations__)
print(f.__annotate__(1))
