# tier: 2
# features: attributes, getattr
# expect: stdout
class C:
    def __getattr__(self, name): return 'fallback'
c = C(); print(c.x)
try: object.__getattribute__(c, 'x')
except Exception as e: print(type(e).__name__)
