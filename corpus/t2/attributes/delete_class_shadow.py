# tier: 2
# features: attributes, getattr
# expect: stdout
class C: x = 1
c = C()
try: del c.x
except Exception as e: print(type(e).__name__)
print(c.x, C.x)
