# tier: 6
# features: operator
# expect: stdout
from operator import index
class C:
    def __index__(self): return 2**70
print(index(C()), index(True))
try: index(2.0)
except Exception as e: print(type(e).__name__)
