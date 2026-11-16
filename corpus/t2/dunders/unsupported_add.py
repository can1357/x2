# tier: 2
# features: dunders
# expect: stdout
class C:
    def __add__(self, other): return NotImplemented
    def __radd__(self, other): print('reflected'); return 1
try: C() + C()
except Exception as e: print(type(e).__name__)
