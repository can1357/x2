# tier: 2
# features: descriptors, property
# expect: stdout
class C:
    @property
    def x(self): return 1
c = C(); c.__dict__['x'] = 8
print(c.x)
try: c.x = 2
except Exception as e: print(type(e).__name__)
