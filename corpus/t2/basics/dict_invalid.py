# tier: 2
# features: basics
# expect: stdout
class C: pass
c = C()
try: c.__dict__ = []
except Exception as e: print(type(e).__name__)
print(vars(c))
