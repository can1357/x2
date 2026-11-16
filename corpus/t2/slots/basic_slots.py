# tier: 2
# features: slots
# expect: stdout
class C: __slots__ = ('x', 'y')
c = C(); c.x = 3
print(c.x, hasattr(c, 'y'), hasattr(c, '__dict__'))
try: c.z = 1
except Exception as e: print(type(e).__name__)
