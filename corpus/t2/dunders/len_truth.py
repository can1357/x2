# tier: 2
# features: dunders
# expect: stdout
class C:
    def __init__(self, n): self.n = n
    def __len__(self): return self.n
print(bool(C(0)), bool(C(2)), len(C(2)))
try: bool(C(-1))
except Exception as e: print(type(e).__name__)
