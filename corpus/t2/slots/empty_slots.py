# tier: 2
# features: slots
# expect: stdout
class C: __slots__ = ()
c = C(); print(hasattr(c, '__dict__'))
try: c.x = 1
except Exception as e: print(type(e).__name__)
