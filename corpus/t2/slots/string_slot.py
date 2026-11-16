# tier: 2
# features: slots
# expect: stdout
class C: __slots__ = 'value'
c = C(); c.value = 4; print(c.value)
try: c.v = 2
except Exception as e: print(type(e).__name__)
