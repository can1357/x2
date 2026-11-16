# tier: 2
# features: attributes, getattr
# expect: stdout
class C: pass
c = C(); print(getattr(c, 'x', 12))
try: getattr(c, 'x')
except Exception as e: print(type(e).__name__)
