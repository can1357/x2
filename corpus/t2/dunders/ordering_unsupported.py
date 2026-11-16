# tier: 2
# features: dunders
# expect: stdout
class C: pass
try: C() < C()
except Exception as e: print(type(e).__name__)
