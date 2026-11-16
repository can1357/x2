# tier: 2
# features: slots
# expect: stdout
class C: __slots__ = ('x',)
c = C()
try: print(c.x)
except Exception as e: print(type(e).__name__)
c.x = 1; del c.x; print(hasattr(c, 'x'))
