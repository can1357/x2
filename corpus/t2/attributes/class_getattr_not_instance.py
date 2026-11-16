# tier: 2
# features: attributes, getattr
# expect: stdout
class C:
    def __getattr__(self, name): return 1
print(C().x)
try: C.x
except Exception as e: print(type(e).__name__)
