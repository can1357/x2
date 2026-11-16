# tier: 2
# features: dunders
# expect: stdout
class C:
    def __hash__(self): return 'bad'
try: {C(): 1}
except Exception as e: print(type(e).__name__)
