# tier: 4
# features: iterators
# expect: stdout
class I:
    def __iter__(self): return []
try: iter(I())
except Exception as e: print(type(e).__name__)
