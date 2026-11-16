# tier: 6
# features: copy
# expect: stdout
from copy import replace
class C:
    def __init__(self, x): self.x = x
    def __replace__(self, **changes): return C(changes.get('x', self.x))
a = C(1)
print(replace(a, x=3).x, a.x)
try: replace([], x=1)
except Exception as e: print(type(e).__name__)
