# tier: 2
# features: dunders
# expect: stdout
class C:
    __iter__ = None
    def __getitem__(self, i): return 1
try: iter(C())
except Exception as e: print(type(e).__name__)
