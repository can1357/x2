# tier: 2
# features: dunders
# expect: stdout
class C:
    def __bool__(self): return 1
try: bool(C())
except Exception as e: print(type(e).__name__)
