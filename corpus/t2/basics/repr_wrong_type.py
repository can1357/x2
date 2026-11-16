# tier: 2
# features: basics
# expect: stdout
class C:
    def __repr__(self): return 1
try: repr(C())
except Exception as e: print(type(e).__name__)
