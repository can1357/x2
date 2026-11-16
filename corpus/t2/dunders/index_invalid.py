# tier: 2
# features: dunders
# expect: stdout
class C:
    def __index__(self): return 2.0
try: [1, 2][C()]
except Exception as e: print(type(e).__name__)
