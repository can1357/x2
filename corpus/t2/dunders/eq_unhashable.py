# tier: 2
# features: dunders
# expect: stdout
class C:
    def __eq__(self, other): return True
print(C() == C(), C.__hash__ is None)
try: {C(): 1}
except Exception as e: print(type(e).__name__)
